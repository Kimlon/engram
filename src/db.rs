use crate::bindings::Bindings;
use crate::model::{
    Artifact, CleanSession, Conclusion, GraphEdge, JsonlCursor, SourceHealth, TopicPageMeta, Turn,
};
use crate::redact::Redactor;
use crate::tokenizer::Tokenizer;
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: &str = "5";

// Both row types share one FTS corpus so BM25 uses the same document frequencies.
// SQLite autoincrement IDs are positive: doc_id for a session, -chunk_id for an excerpt.
const DELETE_CHUNK_TOKENS: &str =
    "DELETE FROM sessions_fts WHERE rowid IN (SELECT -chunk_id FROM session_chunks WHERE doc_id = ?1)";

pub type SessionTagUpdate = (i64, Vec<String>, Vec<String>, Vec<String>, bool);
pub(crate) type SessionUpsertEntry = (CleanSession, String, Vec<String>);
pub type DbLeakEntry = (String, Vec<String>);
pub(crate) type FileSignatures = Vec<(String, String, String, u32)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaState {
    Fresh,
    Current,
    Outdated(String),
    Corrupt(String),
}

pub struct Database {
    pub conn: Connection,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CachedFileMeta {
    pub agent: String,
    pub dep_sig: String,
    pub session_ids: Vec<String>,
    pub parser_ver: u32,
    pub excluded_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DirtyFileUpdate {
    pub path: String,
    pub agent: String,
    pub dep_sig: String,
    pub parser_ver: u32,
    pub excluded_ids: Vec<String>,
    pub rows: Vec<SourceRecordRow>,
    pub cursor: Option<JsonlCursor>,
}

#[derive(Debug, Clone)]
pub struct CachedClusterTerms {
    pub content_hash: String,
    pub tok_fp: String,
    pub title_terms: HashMap<String, usize>,
    pub prompt_terms: HashMap<String, usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SourceRecordRow {
    pub source_path: String,
    pub canonical_id: String,
    pub native_id: String,
    pub agent: String,
    pub source_priority: u8,
    pub msgs: usize,
    pub raw_chars: usize,
    pub title: String,
    pub title_src: String,
    pub cwd: String,
    pub start: f64,
    pub end: f64,
    pub prompts: Vec<String>,
    pub asst: Vec<String>,
    pub timeline: Vec<Turn>,
    pub truncated_messages: usize,
    pub unsupported_messages: usize,
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub struct StoredSession {
    pub doc_id: i64,
    pub canonical_id: String,
    pub id: String,
    pub agent: String,
    pub title: String,
    pub title_src: String,
    pub cwd: String,
    pub start: f64,
    pub end: f64,
    pub msgs: usize,
    pub raw_chars: usize,
    pub tokens: usize,
    pub source_path: String,
    pub raw_md_path: String,
    pub prompts: Vec<String>,
    pub asst_tail: Vec<String>,
    pub conclusions: Vec<Conclusion>,
    pub artifacts: Vec<Artifact>,
    pub tags: Vec<String>,
    pub entities: Vec<String>,
    pub wiki_pages: Vec<String>,
    pub content_hash: String,
}

impl StoredSession {
    /// Mirror the fields inserted by upsert_sessions_in_tx. The full messages
    /// have already gone to the source archive, FTS and Markdown by this point.
    pub(crate) fn from_new_row(
        doc_id: i64,
        (s, raw_md_path, wiki_pages): SessionUpsertEntry,
    ) -> Self {
        let (prompts, asst_tail) = session_samples(&s);
        Self {
            doc_id,
            canonical_id: s.canonical_id,
            id: s.id,
            agent: s.agent,
            title: s.title,
            title_src: s.title_src,
            cwd: s.cwd,
            start: s.start,
            end: s.end,
            msgs: s.msgs,
            raw_chars: s.raw_chars,
            tokens: s.tokens,
            source_path: s.source_path,
            raw_md_path,
            prompts,
            asst_tail,
            conclusions: s.conclusions,
            artifacts: s.artifacts,
            tags: s.tags,
            entities: s.entities,
            wiki_pages,
            content_hash: s.content_hash,
        }
    }
}

// Match the complete column order and tokenizer options before grouping
// FTS scores. A legacy or custom virtual table keeps the native query.
macro_rules! fts_definition {
    () => {
        "USING fts5(
                title_tok,
                tags_tok,
                prompts_tok,
                conclusions_tok,
                artifacts_tok,
                body_tok,
                tokenize = 'unicode61 remove_diacritics 2'
            )"
    };
}

impl Database {
    /// Read-write open at an arbitrary DB path (used both for live DB and staging DB on `--force`/migration).
    /// Refuses to silently stamp `schema_version` onto an unmigrated older DB!
    pub fn open_at_path(db_path: &Path) -> Result<Self> {
        Self::open_for_build(db_path, 0)
    }

    pub(crate) fn open_for_build(db_path: &Path, input_files: usize) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let existed = db_path.try_exists()? && db_path.metadata()?.len() > 0;
        let db = Self {
            conn: Connection::open(db_path)
                .with_context(|| format!("failed to open sqlite db at {}", db_path.display()))?,
            path: db_path.to_path_buf(),
        };
        // Changing journal_mode already writes to the database. Reject a
        // missing or old version before any setup of an existing archive.
        if existed {
            let version = db.get_meta("schema_version").context(
                "cannot read archive schema version; run engram build to migrate safely",
            )?;
            if version.as_deref() != Some(SCHEMA_VERSION) {
                bail!(
                    "database schema version mismatch at {} (found {}, expected {SCHEMA_VERSION}); run `engram build` to migrate safely",
                    db_path.display(), version.as_deref().unwrap_or("missing")
                );
            }
        }
        // Set this only before the first write. Larger pages reduce overflow
        // for archived conversations, but waste space on small databases.
        // Never VACUUM or rewrite an existing archive to change its layout.
        if !existed && input_files >= 1024 {
            db.conn.execute_batch("PRAGMA page_size = 16384;")?;
        }
        db.conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA secure_delete = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -32000;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;",
        )?;
        db.init_schema_non_destructive()?;
        Ok(db)
    }

    /// Read-write open used ONLY by build/init/mutation paths.
    pub fn open(kb_root: &Path) -> Result<Self> {
        let db_path = kb_root.join("_system").join("engram.db");
        Self::open_at_path(&db_path)
    }

    /// Distinguish fresh DB, current schema, version mismatch, and unreadable/corrupt DB.
    pub fn schema_state(kb_root: &Path) -> SchemaState {
        match Self::current_reader(kb_root, None) {
            Ok(_) => SchemaState::Current,
            Err(state) => state,
        }
    }

    /// Keep the exact connection that passed the schema check. An index
    /// snapshot can then read metadata and signatures without reopening the
    /// archive or creating empty WAL sidecars for an otherwise quiet DB.
    pub(crate) fn current_reader(
        kb_root: &Path,
        lock: Option<&crate::builder::KbReadLock>,
    ) -> Result<Self, SchemaState> {
        let path = kb_root.join("_system/engram.db");
        if !path.exists() {
            return Err(SchemaState::Fresh);
        }
        let con = match lock.and_then(|l| Self::quiet_reader(&path, l).ok().flatten()) {
            Some(con) => con,
            None => Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| SchemaState::Corrupt(e.to_string()))?,
        };
        let _ = con.execute_batch("PRAGMA busy_timeout = 3000;");
        match con
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
        {
            Ok(Some(v)) if v == SCHEMA_VERSION => Ok(Self { conn: con, path }),
            Ok(Some(v)) => Err(SchemaState::Outdated(v)),
            Ok(None) => Err(SchemaState::Outdated("missing".into())),
            Err(e) => Err(SchemaState::Corrupt(e.to_string())),
        }
    }

    pub fn needs_migration(kb_root: &Path) -> bool {
        matches!(
            Self::schema_state(kb_root),
            SchemaState::Outdated(_) | SchemaState::Corrupt(_)
        )
    }

    /// Run a checked `PRAGMA wal_checkpoint(TRUNCATE)` and fail if SQLite reports `busy != 0`.
    pub fn checkpoint_truncate(&self) -> Result<()> {
        let (busy, _log, _checkpointed): (i64, i64, i64) =
            self.conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
        if busy != 0 {
            bail!("sqlite wal_checkpoint(TRUNCATE) blocked by active reader (busy={busy})");
        }
        Ok(())
    }

    /// Flush WAL checkpoint cleanly, verify `busy == 0`, switch to DELETE mode, and close.
    pub fn checkpoint_and_close(self) -> Result<()> {
        self.checkpoint_truncate()
            .context("failed checkpointing sqlite database")?;
        let mode: String = self
            .conn
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            .context("failed switching staging sqlite journal_mode to DELETE")?;
        if !mode.eq_ignore_ascii_case("delete") {
            bail!("failed switching sqlite journal_mode to delete (got {mode})");
        }
        drop(self.conn);
        Ok(())
    }

    /// Strict read-only open for search/show/topics/related/stats/lint — zero write lock contention!
    /// Only locked_reader may use immutable mode after confirming a quiet archive.
    pub fn open_readonly(kb_root: &Path) -> Result<Self> {
        let db_path = kb_root.join("_system").join("engram.db");
        Self::open_readonly_at_path(&db_path)
    }

    /// A normal read-only SQLite connection can create -wal and -shm.
    /// Only the shared archive lock and a quiet database allow an immutable
    /// read. A live journal may contain newer committed data.
    pub(crate) fn open_snapshot(kb_root: &Path, lock: &crate::builder::KbReadLock) -> Result<Self> {
        Self::locked_reader(kb_root, lock).map(|(db, _)| db)
    }

    pub(crate) fn open_for_search(
        kb_root: &Path,
        lock: &crate::builder::KbReadLock,
    ) -> Result<Self> {
        let (db, quiet) = Self::locked_reader(kb_root, lock)?;
        if quiet {
            db.map_search_pages();
        }
        Ok(db)
    }

    fn quiet_reader(path: &Path, lock: &crate::builder::KbReadLock) -> Result<Option<Connection>> {
        if lock.is_held()
            && path.to_str().is_some()
            && path.symlink_metadata().is_ok_and(|m| m.is_file())
            && !path.with_extension("db-wal").try_exists()?
            && !path.with_extension("db-shm").try_exists()?
            && !path.with_extension("db-journal").try_exists()?
        {
            return open_immutable_uri(path).map(Some);
        }
        Ok(None)
    }

    /// Only map pages on a quiet reader protected by the shared archive lock.
    pub(crate) fn locked_reader(
        kb_root: &Path,
        lock: &crate::builder::KbReadLock,
    ) -> Result<(Self, bool)> {
        let path = kb_root.join("_system/engram.db");
        if let Some(conn) = Self::quiet_reader(&path, lock)? {
            return Ok((Self { conn, path }, true));
        }
        Self::open_readonly_at_path(&path).map(|db| (db, false))
    }

    pub(crate) fn map_search_pages(&self) {
        // Parallel rankers can share clean file-backed pages. Keep the
        // smaller window on 32-bit targets. SQLite may decline the hint.
        let _ = self.conn.execute_batch(if usize::BITS >= 64 {
            "PRAGMA mmap_size=1073741824;"
        } else {
            "PRAGMA mmap_size=134217728;"
        });
    }

    pub fn open_readonly_at_path(db_path: &Path) -> Result<Self> {
        if !db_path.exists() {
            bail!(
                "archive database not found at {} (run `engram build` first)",
                db_path.display()
            );
        }
        // An open or setup error is not evidence of an immutable database.
        // In particular, a WAL can still contain the latest committed pages.
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| {
            format!(
                "failed to open archive database read-only at {}",
                db_path.display()
            )
        })?;
        conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;")?;
        Ok(Self {
            conn,
            path: db_path.to_path_buf(),
        })
    }

    fn init_schema_non_destructive(&self) -> Result<()> {
        self.conn.execute_batch(concat!(
            "CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS file_cache (
                path TEXT PRIMARY KEY,
                agent TEXT NOT NULL,
                dep_sig TEXT NOT NULL,
                session_ids TEXT NOT NULL,
                parser_ver INTEGER NOT NULL DEFAULT 0,
                excluded_ids TEXT NOT NULL DEFAULT '[]'
            );
            CREATE TABLE IF NOT EXISTS jsonl_cursors (
                path TEXT PRIMARY KEY,
                byte_offset INTEGER NOT NULL,
                prefix_sha256 TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS session_cluster_terms (
                canonical_id TEXT PRIMARY KEY,
                content_hash TEXT NOT NULL,
                tok_fp TEXT NOT NULL,
                title_terms_json TEXT NOT NULL,
                prompt_terms_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS file_secret_cache (
                path TEXT PRIMARY KEY,
                dep_sig TEXT NOT NULL,
                has_secrets INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS source_records (
                source_path TEXT NOT NULL,
                canonical_id TEXT NOT NULL,
                native_id TEXT NOT NULL,
                agent TEXT NOT NULL,
                source_priority INTEGER NOT NULL,
                msgs INTEGER NOT NULL,
                raw_chars INTEGER NOT NULL,
                title TEXT NOT NULL,
                title_src TEXT NOT NULL,
                cwd TEXT NOT NULL,
                start_ts REAL NOT NULL,
                end_ts REAL NOT NULL,
                prompts_json TEXT NOT NULL,
                asst_json TEXT NOT NULL,
                timeline_json TEXT NOT NULL DEFAULT '[]',
                truncated_messages INTEGER NOT NULL DEFAULT 0,
                unsupported_messages INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (source_path, canonical_id)
            );
            CREATE INDEX IF NOT EXISTS idx_sr_canonical ON source_records(canonical_id);

            CREATE TABLE IF NOT EXISTS sessions (
                doc_id INTEGER PRIMARY KEY AUTOINCREMENT,
                canonical_id TEXT UNIQUE NOT NULL,
                id TEXT NOT NULL,
                agent TEXT NOT NULL,
                title TEXT NOT NULL,
                title_src TEXT NOT NULL,
                cwd TEXT NOT NULL,
                start_ts REAL NOT NULL,
                end_ts REAL NOT NULL,
                msgs INTEGER NOT NULL,
                raw_chars INTEGER NOT NULL,
                tokens INTEGER NOT NULL,
                source_path TEXT NOT NULL,
                raw_md_path TEXT NOT NULL,
                prompts_json TEXT NOT NULL,
                asst_tail_json TEXT NOT NULL,
                conclusions_json TEXT NOT NULL,
                artifacts_json TEXT NOT NULL,
                tags_json TEXT NOT NULL,
                entities_json TEXT NOT NULL,
                wiki_pages_json TEXT NOT NULL,
                content_hash TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_id ON sessions(id);
            CREATE INDEX IF NOT EXISTS idx_sessions_end ON sessions(end_ts DESC);
            CREATE INDEX IF NOT EXISTS idx_sessions_agent ON sessions(agent);
            CREATE INDEX IF NOT EXISTS idx_sessions_cwd ON sessions(cwd);

            CREATE VIRTUAL TABLE IF NOT EXISTS sessions_fts ",
            fts_definition!(),
            ";

            CREATE TABLE IF NOT EXISTS session_chunks (
                chunk_id INTEGER PRIMARY KEY AUTOINCREMENT,
                doc_id INTEGER NOT NULL,
                role TEXT NOT NULL,
                msg_idx INTEGER NOT NULL,
                char_start INTEGER NOT NULL,
                char_end INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_chunks_doc ON session_chunks(doc_id);

            CREATE TABLE IF NOT EXISTS substring_blocks_v1 (
                block INTEGER PRIMARY KEY, bits BLOB NOT NULL, checksum BLOB NOT NULL
            );

            CREATE TABLE IF NOT EXISTS entity_edges (
                source TEXT NOT NULL,
                target TEXT NOT NULL,
                weight INTEGER NOT NULL,
                sessions_json TEXT NOT NULL,
                PRIMARY KEY (source, target)
            );
            CREATE INDEX IF NOT EXISTS idx_edges_source ON entity_edges(source, weight DESC);
            CREATE INDEX IF NOT EXISTS idx_edges_target ON entity_edges(target, weight DESC);

            CREATE TABLE IF NOT EXISTS topic_pages (
                slug TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                file_path TEXT NOT NULL,
                sessions_json TEXT NOT NULL,
                related_json TEXT NOT NULL,
                payload_chars INTEGER NOT NULL,
                payload_tokens INTEGER NOT NULL,
                covered_chars INTEGER NOT NULL,
                covered_tokens INTEGER NOT NULL,
                read_hint TEXT NOT NULL,
                is_archive INTEGER NOT NULL
            );",
        ))?;
        self.set_meta("schema_version", SCHEMA_VERSION)?;
        Ok(())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
            .query_row([key], |r| r.get(0))
            .optional()
            .map_err(Into::into)
    }

    pub fn ensure_consistent_for_read(&self, kb_root: &Path) -> Result<()> {
        if kb_root.join("_system").join("build.intent").exists() {
            bail!("archive has an interrupted build (build.intent present); run `engram build` to repair before reading");
        }
        if self.get_meta("schema_version")?.as_deref() != Some(SCHEMA_VERSION) {
            bail!("archive schema differs from this version; run `engram build` to migrate before reading");
        }
        if self.get_meta("build_in_progress")?.as_deref() == Some("1") {
            bail!("archive has an interrupted build (build_in_progress=1); run `engram build` to repair before reading");
        }
        crate::privacy::Policy::load(kb_root)?.verify(self)
    }

    /// Read-side freshness checks never need the (sometimes very large)
    /// session ID and exclusion lists used to reconcile a build.
    pub(crate) fn file_signatures(&self) -> Result<FileSignatures> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, agent, dep_sig, parser_ver FROM file_cache")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn sources_with_masked_workspace(&self) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT source_path FROM source_records WHERE instr(cwd, '***') > 0",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn load_file_cache(&self) -> Result<HashMap<String, CachedFileMeta>> {
        let has_parser_ver = table_has_column(&self.conn, "file_cache", "parser_ver")?;
        let has_excluded_ids = table_has_column(&self.conn, "file_cache", "excluded_ids")?;
        let mut map = HashMap::new();
        if has_parser_ver && has_excluded_ids {
            let mut stmt = self.conn.prepare(
                "SELECT path, agent, dep_sig, session_ids, parser_ver, excluded_ids FROM file_cache",
            )?;
            let rows = stmt.query_map([], |r| {
                let path: String = r.get(0)?;
                let agent: String = r.get(1)?;
                let dep_sig: String = r.get(2)?;
                let parser_ver: i64 = r.get(4)?;
                let session_ids: Vec<String> = parse_json_col(r, 3)?;
                let excluded_ids: Vec<String> = parse_json_col(r, 5)?;
                Ok((
                    path,
                    CachedFileMeta {
                        agent,
                        dep_sig,
                        session_ids,
                        parser_ver: parser_ver.max(0) as u32,
                        excluded_ids,
                    },
                ))
            })?;
            for row in rows {
                let (k, v) = row?;
                map.insert(k, v);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare("SELECT path, agent, dep_sig, session_ids FROM file_cache")?;
            let rows = stmt.query_map([], |r| {
                let path: String = r.get(0)?;
                let agent: String = r.get(1)?;
                let dep_sig: String = r.get(2)?;
                let session_ids: Vec<String> = parse_json_col(r, 3)?;
                Ok((
                    path,
                    CachedFileMeta {
                        agent,
                        dep_sig,
                        session_ids,
                        parser_ver: 0,
                        excluded_ids: Vec::new(),
                    },
                ))
            })?;
            for row in rows {
                let (k, v) = row?;
                map.insert(k, v);
            }
        }
        Ok(map)
    }

    /// Transactional full clear used when `--force` rebuilds cleanly.
    pub fn clear_all_tx(&mut self) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "DELETE FROM file_cache;
             DELETE FROM jsonl_cursors;
             DELETE FROM file_secret_cache;
             DELETE FROM source_records;
             DELETE FROM session_cluster_terms;
             DELETE FROM session_chunks;
             DELETE FROM sessions_fts;
             DELETE FROM sessions;
             DELETE FROM entity_edges;
             DELETE FROM topic_pages;",
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Resume exactly this file's own sanitized record, not the winner
    /// (which can be a different source for the same thread).
    pub(crate) fn jsonl_checkpoint(
        &self,
        path: &str,
        agent: &str,
    ) -> Result<Option<(JsonlCursor, SourceRecordRow)>> {
        Ok(self.conn.query_row(
            "SELECT source_path, canonical_id, native_id, agent, source_priority, msgs, raw_chars,
                    title, title_src, cwd, start_ts, end_ts, prompts_json, asst_json,
                    timeline_json, truncated_messages, unsupported_messages, byte_offset, prefix_sha256
               FROM source_records JOIN jsonl_cursors ON path=source_path
              WHERE source_path=?1 AND agent=?2 AND truncated_messages=0",
            [path,agent], |r| Ok((JsonlCursor{offset:r.get(17)?,prefix_sha256:r.get(18)?},row_to_source_record(r)?))
        ).optional()?)
    }

    pub fn load_source_records_for_canonical(
        &self,
        canonical_id: &str,
    ) -> Result<Vec<SourceRecordRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT source_path, canonical_id, native_id, agent, source_priority, msgs, raw_chars,
                    title, title_src, cwd, start_ts, end_ts, prompts_json, asst_json,
                    timeline_json, truncated_messages, unsupported_messages
             FROM source_records
             WHERE canonical_id = ?1
             ORDER BY msgs DESC, raw_chars DESC, source_priority DESC, source_path ASC",
        )?;
        let rows = stmt.query_map(params![canonical_id], row_to_source_record)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn load_winning_source_record(
        &self,
        canonical_id: &str,
    ) -> Result<Option<SourceRecordRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT source_path, canonical_id, native_id, agent, source_priority, msgs, raw_chars,
                    title, title_src, cwd, start_ts, end_ts, prompts_json, asst_json,
                    timeline_json, truncated_messages, unsupported_messages
             FROM source_records
             WHERE canonical_id = ?1 AND source_path =
                 (SELECT source_path FROM sessions WHERE canonical_id = ?1)",
        )?;
        Ok(stmt
            .query_row(params![canonical_id], row_to_source_record)
            .optional()?)
    }

    /// Stream the selected winners in a single bounded query. Starting at
    /// json_each keeps both lookups indexed even for a tiny project window.
    pub(crate) fn visit_winners(
        &self,
        ids: &[&str],
        mut visit: impl FnMut(usize, SourceRecordRow),
    ) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT r.source_path,r.canonical_id,r.native_id,r.agent,r.source_priority,r.msgs,r.raw_chars,
                    r.title,r.title_src,r.cwd,r.start_ts,r.end_ts,r.prompts_json,r.asst_json,
                    r.timeline_json,r.truncated_messages,r.unsupported_messages,requested.key
             FROM json_each(?1) AS requested
             CROSS JOIN sessions s ON s.canonical_id=requested.value
             CROSS JOIN source_records r ON r.canonical_id=s.canonical_id AND r.source_path=s.source_path",
        )?;
        let mut rows = stmt.query([serde_json::to_string(ids)?])?;
        while let Some(row) = rows.next()? {
            visit(row.get(17)?, row_to_source_record(row)?);
        }
        Ok(())
    }

    pub fn max_session_end_ts(&self) -> Result<f64> {
        let ts: f64 =
            self.conn
                .query_row("SELECT COALESCE(MAX(end_ts), 0.0) FROM sessions", [], |r| {
                    r.get(0)
                })?;
        Ok(ts)
    }

    pub fn load_all_canonical_ids_in_sources(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT canonical_id FROM source_records ORDER BY canonical_id ASC",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn load_all_source_records(&self) -> Result<Vec<SourceRecordRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT source_path, canonical_id, native_id, agent, source_priority, msgs, raw_chars,
                    title, title_src, cwd, start_ts, end_ts, prompts_json, asst_json,
                    timeline_json, truncated_messages, unsupported_messages
             FROM source_records",
        )?;
        let rows = stmt.query_map([], row_to_source_record)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Re-redact retained `source_records` in bounded keyset batches (no full-DB RAM spike),
    /// recalculating `raw_chars` so multi-source winner tie-breaking matches full builds!
    pub fn re_redact_source_records(
        &mut self,
        redactor: &Redactor,
        replaced: &[&str],
    ) -> Result<usize> {
        let mut changed = 0;
        let replaced = serde_json::to_string(replaced)?;
        const BATCH_SIZE: i64 = 200;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut sel = tx.prepare(
                "SELECT source_path, canonical_id, native_id, agent, source_priority, msgs, raw_chars,
                        title, title_src, cwd, start_ts, end_ts, prompts_json, asst_json,
                    timeline_json, truncated_messages, unsupported_messages
                 FROM source_records
                 WHERE ((source_path > ?1) OR (source_path = ?1 AND canonical_id > ?2))
                   AND source_path NOT IN (SELECT value FROM json_each(?4))
                 ORDER BY source_path ASC, canonical_id ASC
                 LIMIT ?3",
            )?;
            let mut upd = tx.prepare(
                "UPDATE source_records
                 SET title = ?3, cwd = ?4, prompts_json = ?5, asst_json = ?6, raw_chars = ?7
                 WHERE source_path = ?1 AND canonical_id = ?2",
            )?;

            let mut cursor_sp = String::new();
            let mut cursor_cid = String::new();
            loop {
                let mut batch = Vec::new();
                {
                    let rows = sel.query_map(
                        params![&cursor_sp, &cursor_cid, BATCH_SIZE, &replaced],
                        row_to_source_record,
                    )?;
                    for r in rows {
                        batch.push(r?);
                    }
                }
                if batch.is_empty() {
                    break;
                }
                for row in &batch {
                    let title = redactor.redact(&row.title);
                    let cwd = redactor.redact(&row.cwd);
                    let prompts: Vec<String> =
                        row.prompts.iter().map(|p| redactor.redact(p)).collect();
                    let asst: Vec<String> = row.asst.iter().map(|a| redactor.redact(a)).collect();
                    let raw_chars = prompts.iter().map(|s| s.chars().count()).sum::<usize>()
                        + asst.iter().map(|s| s.chars().count()).sum::<usize>();
                    if title == row.title
                        && cwd == row.cwd
                        && prompts == row.prompts
                        && asst == row.asst
                        && raw_chars == row.raw_chars
                    {
                        continue;
                    }
                    changed += upd.execute(params![
                        row.source_path,
                        row.canonical_id,
                        title,
                        cwd,
                        serde_json::to_string(&prompts)?,
                        serde_json::to_string(&asst)?,
                        raw_chars as i64,
                    ])?;
                    if row.agent == "claude" {
                        tx.execute(
                            "DELETE FROM jsonl_cursors WHERE path=?1",
                            [&row.source_path],
                        )?;
                    }
                }
                if let Some(last) = batch.last() {
                    cursor_sp = last.source_path.clone();
                    cursor_cid = last.canonical_id.clone();
                }
                if (batch.len() as i64) < BATCH_SIZE {
                    break;
                }
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn load_all_canonical_ids_in_sessions(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT canonical_id FROM sessions ORDER BY canonical_id ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Count only the selected transcript of each searchable session. Calculate
    /// this once per build so a status call never has to read entire transcripts.
    pub fn update_health(&self) -> Result<()> {
        let mut health = BTreeMap::<String, SourceHealth>::new();
        let mut stmt = self.conn.prepare(
            "SELECT s.agent, count(*), sum(r.prompts_json <> '[]' AND r.asst_json = '[]'),
                    sum(trim(s.cwd) = ''), sum(r.timeline_json = '[]'),
                    sum(r.truncated_messages), sum(r.unsupported_messages)
             FROM sessions s JOIN source_records r USING (canonical_id, source_path)
             GROUP BY s.agent",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            health.insert(
                r.get(0)?,
                SourceHealth {
                    sessions: r.get(1)?,
                    prompt_only: r.get(2)?,
                    missing_cwd: r.get(3)?,
                    timeline_unknown: r.get(4)?,
                    truncated_messages: r.get(5)?,
                    unsupported_messages: r.get(6)?,
                    ..Default::default()
                },
            );
        }
        let mut stmt = self.conn.prepare(
            "SELECT f.agent, count(DISTINCT ex.value),
                    sum(f.session_ids='[]' AND f.excluded_ids='[]')
             FROM file_cache f LEFT JOIN json_each(f.excluded_ids) ex GROUP BY f.agent",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let stat = health.entry(r.get(0)?).or_default();
            stat.excluded_sessions = r.get(1)?;
            stat.empty_files = r.get(2)?;
        }
        self.set_meta("archive_health", &serde_json::to_string(&health)?)
    }

    pub fn health(
        &self,
        skipped: &[crate::adapters::SkippedSourceFile],
    ) -> Result<BTreeMap<String, SourceHealth>> {
        let mut health: BTreeMap<String, SourceHealth> = self
            .get_meta("archive_health")?
            .map(|text| serde_json::from_str(&text))
            .transpose()?
            .unwrap_or_default();
        // Raw quality is cached at build time. Manual projects take effect
        // immediately, including when a bound session goes offline.
        for stat in health.values_mut() {
            stat.unassigned = stat.missing_cwd;
        }
        let bindings = Bindings::load(self)?;
        if bindings.iter().next().is_some() {
            let general: Vec<_> = bindings
                .iter()
                .filter_map(|(id, cwd)| cwd.is_empty().then_some(id))
                .collect();
            let mut stmt = self.conn.prepare(
                "SELECT agent, count(*), sum(trim(cwd) = ''),
                        sum(canonical_id IN (SELECT value FROM json_each(?2))) FROM sessions
                 WHERE canonical_id IN (SELECT value FROM json_each(?1)) GROUP BY agent",
            )?;
            let mut rows = stmt.query([
                bindings.active_ids_json()?,
                serde_json::to_string(&general)?,
            ])?;
            while let Some(row) = rows.next()? {
                let stat = health.entry(row.get::<_, String>(0)?).or_default();
                stat.workspace_overrides = row.get(1)?;
                stat.unassigned = stat.missing_cwd.saturating_sub(row.get(2)?);
                stat.general = row.get(3)?;
            }
        }
        for file in skipped {
            health
                .entry(file.agent.clone())
                .or_default()
                .oversized_files += 1;
        }
        Ok(health)
    }

    pub fn count_sessions(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
        Ok(n.max(0) as usize)
    }

    /// Single atomic IMMEDIATE transaction publishing file_cache + source_records + deletions + sessions + sessions_fts!
    #[allow(clippy::too_many_arguments)]
    pub fn commit_incremental_atomically(
        &mut self,
        removed_paths: &[String],
        dirty_updates: &[DirtyFileUpdate],
        to_delete: &[String],
        to_upsert: &[(CleanSession, String, Vec<String>)],
        tokenizer: &Tokenizer,
    ) -> Result<(Vec<String>, usize)> {
        self.stage_sources(removed_paths, dirty_updates)?
            .commit_after_snapshots(to_delete, to_upsert, tokenizer, &mut || Ok(()))
            .map(|(paths, count, _)| (paths, count))
    }

    // The writer connection stays on its original thread. Source changes
    // are not visible until the same transaction publishes the FTS rows.
    pub(crate) fn stage_sources(
        &mut self,
        removed_paths: &[String],
        dirty_updates: &[DirtyFileUpdate],
    ) -> Result<PendingChanges<'_>> {
        let fresh_files;
        let mut source_changes = 0;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut del_fc = tx.prepare("DELETE FROM file_cache WHERE path = ?1")?;
            let mut del_cursor = tx.prepare("DELETE FROM jsonl_cursors WHERE path=?1")?;
            let mut ins_cursor = tx.prepare(
                "INSERT INTO jsonl_cursors (path, byte_offset, prefix_sha256) VALUES (?1,?2,?3)",
            )?;
            let mut del_fsc = tx.prepare("DELETE FROM file_secret_cache WHERE path = ?1")?;
            let mut del_sr = tx.prepare("DELETE FROM source_records WHERE source_path = ?1")?;
            let mut del_missing = tx.prepare(
                "DELETE FROM source_records WHERE source_path = ?1
                   AND canonical_id NOT IN (SELECT value FROM json_each(?2))",
            )?;
            let mut ins_fc = tx.prepare(
                "INSERT INTO file_cache (path, agent, dep_sig, session_ids, parser_ver, excluded_ids)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(path) DO UPDATE SET
                   agent = excluded.agent,
                   dep_sig = excluded.dep_sig,
                   session_ids = excluded.session_ids,
                   parser_ver = excluded.parser_ver,
                   excluded_ids = excluded.excluded_ids",
            )?;
            let mut ins_sr = tx.prepare(
                "INSERT INTO source_records (
                    source_path, canonical_id, native_id, agent, source_priority, msgs, raw_chars,
                    title, title_src, cwd, start_ts, end_ts, prompts_json, asst_json,
                    timeline_json, truncated_messages, unsupported_messages
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                 ON CONFLICT(source_path, canonical_id) DO UPDATE SET
                    native_id = excluded.native_id,
                    agent = excluded.agent,
                    source_priority = excluded.source_priority,
                    msgs = excluded.msgs,
                    raw_chars = excluded.raw_chars,
                    title = excluded.title,
                    title_src = excluded.title_src,
                    cwd = excluded.cwd,
                    start_ts = excluded.start_ts,
                    end_ts = excluded.end_ts,
                    prompts_json = excluded.prompts_json,
                    asst_json = excluded.asst_json,
                    timeline_json = excluded.timeline_json,
                    truncated_messages = excluded.truncated_messages,
                    unsupported_messages = excluded.unsupported_messages
                 WHERE (native_id, agent, source_priority, msgs, raw_chars, title, title_src, cwd,
                        start_ts, end_ts, prompts_json, asst_json, timeline_json,
                        truncated_messages, unsupported_messages)
                    IS NOT (excluded.native_id, excluded.agent, excluded.source_priority,
                        excluded.msgs, excluded.raw_chars, excluded.title, excluded.title_src,
                        excluded.cwd, excluded.start_ts, excluded.end_ts, excluded.prompts_json,
                        excluded.asst_json, excluded.timeline_json, excluded.truncated_messages,
                        excluded.unsupported_messages)",
            )?;

            for p in removed_paths {
                del_fc.execute(params![p])?;
                del_cursor.execute([p])?;
                del_fsc.execute(params![p])?;
                source_changes += del_sr.execute(params![p])?;
            }
            // On an empty archive neither row can be stale. Check in this
            // transaction and require distinct, self-contained updates:
            // callers may also submit repeated paths or a partial repair.
            fresh_files = dirty_updates.len() >= 32
                && tx.query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM source_records)
                        AND NOT EXISTS(SELECT 1 FROM jsonl_cursors)",
                    [],
                    |r| r.get::<_, bool>(0),
                )?
                && {
                    let mut seen = std::collections::HashSet::with_capacity(dirty_updates.len());
                    dirty_updates.iter().all(|u| {
                        seen.insert(&u.path) && u.rows.iter().all(|r| r.source_path == u.path)
                    })
                };
            for u in dirty_updates {
                if !fresh_files {
                    del_cursor.execute([&u.path])?;
                }
                if let Some(cursor) = &u.cursor {
                    ins_cursor.execute(params![u.path, cursor.offset, cursor.prefix_sha256])?;
                }
                let mut cids: Vec<_> = u.rows.iter().map(|r| &r.canonical_id).collect();
                cids.sort_unstable();
                cids.dedup();
                // A history file can contain hundreds of sessions. Keep unchanged
                // records in place and remove just the IDs missing in this snapshot.
                let ids = serde_json::to_string(&cids)?;
                if !fresh_files {
                    source_changes += del_missing.execute(params![u.path, ids])?;
                }
                ins_fc.execute(params![
                    u.path,
                    u.agent,
                    u.dep_sig,
                    ids,
                    u.parser_ver as i64,
                    serde_json::to_string(&u.excluded_ids)?,
                ])?;
                for r in &u.rows {
                    source_changes += ins_sr.execute(params![
                        r.source_path,
                        r.canonical_id,
                        r.native_id,
                        r.agent,
                        r.source_priority as i64,
                        r.msgs as i64,
                        r.raw_chars as i64,
                        r.title,
                        r.title_src,
                        r.cwd,
                        r.start,
                        r.end,
                        serde_json::to_string(&r.prompts)?,
                        serde_json::to_string(&r.asst)?,
                        serde_json::to_string(&r.timeline)?,
                        r.truncated_messages as i64,
                        r.unsupported_messages as i64,
                    ])?;
                }
            }
        }
        Ok(PendingChanges {
            tx,
            source_changes,
            fresh_files,
        })
    }
}

pub(crate) struct PendingChanges<'a> {
    tx: rusqlite::Transaction<'a>,
    source_changes: usize,
    fresh_files: bool,
}

impl PendingChanges<'_> {
    pub(crate) fn commit_after_snapshots(
        self,
        to_delete: &[String],
        to_upsert: &[SessionUpsertEntry],
        tokenizer: &Tokenizer,
        before_commit: &mut dyn FnMut() -> Result<()>,
    ) -> Result<(Vec<String>, usize, bool)> {
        let Self {
            tx,
            source_changes,
            fresh_files,
        } = self;
        let dense;
        let mut removed_raw_paths = Vec::new();
        {
            let mut get_del =
                tx.prepare("SELECT doc_id, raw_md_path FROM sessions WHERE canonical_id = ?1")?;
            let mut del_chunk_fts = tx.prepare(DELETE_CHUNK_TOKENS)?;
            let mut del_chunks = tx.prepare("DELETE FROM session_chunks WHERE doc_id = ?1")?;
            let mut del_fts = tx.prepare("DELETE FROM sessions_fts WHERE rowid = ?1")?;
            let mut del_sess = tx.prepare("DELETE FROM sessions WHERE doc_id = ?1")?;
            let mut del_terms =
                tx.prepare("DELETE FROM session_cluster_terms WHERE canonical_id = ?1")?;
            for cid in to_delete {
                del_terms.execute(params![cid])?;
                if let Some((doc_id, raw_md)) = get_del
                    .query_row(params![cid], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })
                    .optional()?
                {
                    del_chunk_fts.execute(params![doc_id])?;
                    del_chunks.execute(params![doc_id])?;
                    del_fts.execute(params![doc_id])?;
                    del_sess.execute(params![doc_id])?;
                    removed_raw_paths.push(raw_md);
                }
            }
            drop(get_del);
            drop(del_chunk_fts);
            drop(del_chunks);
            drop(del_fts);
            drop(del_sess);
            drop(del_terms);

            // Skip redundant per-row FTS deletes only when the transaction
            // itself sees neither existing entries nor orphaned chunks.
            let empty = to_upsert.len() >= 32
                && to_upsert.windows(2).all(|w|w[0].0.canonical_id<w[1].0.canonical_id)
                && tx.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM sessions_fts) AND NOT EXISTS(SELECT 1 FROM session_chunks)",
                [], |r| r.get::<_, bool>(0))?;
            // A strictly ordered batch on a new table contains only inserts.
            // A trigger could move a previously inserted row even later in
            // this transaction. Keep looking up the final keys in that case.
            let inserting = empty
                && tx.query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM sessions)
                    AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger')
                    AND NOT EXISTS(SELECT 1 FROM sqlite_temp_schema WHERE type='trigger')",
                    [],
                    |r| r.get::<_, bool>(0),
                )?;
            let ids = upsert_sessions_in_tx(&tx, to_upsert, inserting)?;
            // A gap or a nonzero AUTOINCREMENT watermark invalidates
            // every alignment inferred by the parallel substring builder.
            dense = fresh_files && inserting && ids.iter().copied().eq(1..=to_upsert.len() as i64);
            write_fts(&tx, to_upsert, tokenizer, empty, ids)?;
        }
        // Never make live rows visible before their snapshots are ready.
        // A failed file write rolls the entire transaction back.
        before_commit()?;
        tx.commit()?;
        Ok((removed_raw_paths, source_changes, dense))
    }
}

impl Database {
    /// Delete orphaned sessions and their FTS rows using O(log N) integer `rowid`!
    pub fn delete_sessions_by_canonical(
        &mut self,
        canonical_ids: &[String],
    ) -> Result<Vec<String>> {
        if canonical_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut removed_raw_paths = Vec::new();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut get_row =
                tx.prepare("SELECT doc_id, raw_md_path FROM sessions WHERE canonical_id = ?1")?;
            let mut del_chunk_fts = tx.prepare(DELETE_CHUNK_TOKENS)?;
            let mut del_chunks = tx.prepare("DELETE FROM session_chunks WHERE doc_id = ?1")?;
            let mut del_fts = tx.prepare("DELETE FROM sessions_fts WHERE rowid = ?1")?;
            let mut del_sess = tx.prepare("DELETE FROM sessions WHERE doc_id = ?1")?;
            let mut del_terms =
                tx.prepare("DELETE FROM session_cluster_terms WHERE canonical_id = ?1")?;

            for cid in canonical_ids {
                del_terms.execute(params![cid])?;
                if let Some((doc_id, raw_md)) = get_row
                    .query_row(params![cid], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })
                    .optional()?
                {
                    del_chunk_fts.execute(params![doc_id])?;
                    del_chunks.execute(params![doc_id])?;
                    del_fts.execute(params![doc_id])?;
                    del_sess.execute(params![doc_id])?;
                    removed_raw_paths.push(raw_md);
                }
            }
        }
        tx.commit()?;
        Ok(removed_raw_paths)
    }

    /// Upsert sessions + FTS5 rows keyed by integer `doc_id == rowid` (zero FTS full scans!).
    pub fn upsert_sessions(
        &mut self,
        sessions: &[(CleanSession, String, Vec<String>)],
        tokenizer: &Tokenizer,
    ) -> Result<()> {
        if sessions.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids = upsert_sessions_in_tx(&tx, sessions, false)?;
        write_fts(&tx, sessions, tokenizer, false, ids)?;
        tx.commit()?;
        Ok(())
    }

    pub fn load_session_cluster_terms(&self) -> Result<HashMap<String, CachedClusterTerms>> {
        let mut map = HashMap::new();
        let has_tbl: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_cluster_terms'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !has_tbl {
            return Ok(map);
        }
        let mut stmt = self.conn.prepare(
            "SELECT canonical_id, content_hash, tok_fp, title_terms_json, prompt_terms_json
             FROM session_cluster_terms",
        )?;
        let rows = stmt.query_map([], |r| {
            let cid: String = r.get(0)?;
            let content_hash: String = r.get(1)?;
            let tok_fp: String = r.get(2)?;
            let title_terms: HashMap<String, usize> = parse_json_col(r, 3)?;
            let prompt_terms: HashMap<String, usize> = parse_json_col(r, 4)?;
            Ok((
                cid,
                CachedClusterTerms {
                    content_hash,
                    tok_fp,
                    title_terms,
                    prompt_terms,
                },
            ))
        })?;
        for r in rows {
            let (cid, entry) = r?;
            map.insert(cid, entry);
        }
        Ok(map)
    }

    pub fn sync_session_cluster_terms(
        &mut self,
        upserts: &[(String, CachedClusterTerms)],
        stale_cids: &[String],
    ) -> Result<()> {
        if upserts.is_empty() && stale_cids.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut del =
                tx.prepare("DELETE FROM session_cluster_terms WHERE canonical_id = ?1")?;
            for cid in stale_cids {
                del.execute(params![cid])?;
            }
            let mut ins = tx.prepare(
                "INSERT INTO session_cluster_terms (
                    canonical_id, content_hash, tok_fp, title_terms_json, prompt_terms_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(canonical_id) DO UPDATE SET
                    content_hash = excluded.content_hash,
                    tok_fp = excluded.tok_fp,
                    title_terms_json = excluded.title_terms_json,
                    prompt_terms_json = excluded.prompt_terms_json",
            )?;
            for (cid, entry) in upserts {
                ins.execute(params![
                    cid,
                    entry.content_hash,
                    entry.tok_fp,
                    serde_json::to_string(&entry.title_terms)?,
                    serde_json::to_string(&entry.prompt_terms)?,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Update tags/entities/wiki_pages and rewrite FTS rows ONLY for sessions whose tags/entities changed,
    /// using O(log N) integer `rowid`!
    pub fn update_session_tags_and_pages(
        &mut self,
        updates: &[SessionTagUpdate],
        tokenizer: &Tokenizer,
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut upd = tx.prepare(
                "UPDATE sessions SET tags_json = ?2, entities_json = ?3, wiki_pages_json = ?4 WHERE doc_id = ?1",
            )?;
            let indexed: bool =
                tx.query_row("SELECT EXISTS(SELECT 1 FROM sessions_fts)", [], |r| {
                    r.get(0)
                })?;
            let mut update_fts =
                tx.prepare("UPDATE sessions_fts SET tags_tok=?2 WHERE rowid=?1")?;

            for (doc_id, tags, entities, wiki_pages, tags_changed) in updates {
                upd.execute(params![
                    doc_id,
                    serde_json::to_string(tags)?,
                    serde_json::to_string(entities)?,
                    serde_json::to_string(wiki_pages)?,
                ])?;

                if indexed && *tags_changed {
                    let tags_tok = safe_fts_tokens(
                        tokenizer,
                        &format!("{} {}", tags.join(" "), entities.join(" ")),
                    );
                    update_fts.execute(params![doc_id, tags_tok])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn replace_graph_and_topics(
        &mut self,
        edges: &[GraphEdge],
        pages: &[TopicPageMeta],
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM entity_edges", [])?;
        tx.execute("DELETE FROM topic_pages", [])?;
        {
            let mut ins_edge = tx.prepare(
                "INSERT INTO entity_edges (source, target, weight, sessions_json)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for e in edges {
                ins_edge.execute(params![
                    e.source,
                    e.target,
                    e.weight as i64,
                    serde_json::to_string(&e.sessions)?
                ])?;
            }
            let mut ins_page = tx.prepare(
                "INSERT INTO topic_pages (
                    slug, title, file_path, sessions_json, related_json,
                    payload_chars, payload_tokens, covered_chars, covered_tokens,
                    read_hint, is_archive
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            for p in pages {
                ins_page.execute(params![
                    p.slug,
                    p.title,
                    p.file_path,
                    serde_json::to_string(&p.sessions)?,
                    serde_json::to_string(&p.related_topics)?,
                    p.payload_chars as i64,
                    p.payload_tokens as i64,
                    p.covered_chars as i64,
                    p.covered_tokens as i64,
                    p.read_hint,
                    if p.is_archive { 1i64 } else { 0i64 }
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn optimize_fts(&self) -> Result<()> {
        self.conn.execute(
            "INSERT INTO sessions_fts(sessions_fts) VALUES('optimize')",
            [],
        )?;
        Ok(())
    }

    pub fn load_all_sessions(&self) -> Result<Vec<StoredSession>> {
        let mut out = Vec::new();
        self.visit_all_sessions(&mut |s| out.push(s))?;
        Ok(out)
    }

    /// Validate every column, even for consumers that only retain a few fields.
    pub(crate) fn visit_all_sessions(&self, visit: &mut dyn FnMut(StoredSession)) -> Result<()> {
        self.visit_sessions(true, visit)
    }

    // Wiki and graph generation never retain the assistant preview.
    pub(crate) fn view_sessions(&self) -> Result<Vec<StoredSession>> {
        let mut out = Vec::new();
        self.visit_sessions(false, &mut |s| out.push(s))?;
        Ok(out)
    }

    fn visit_sessions(&self, keep_tail: bool, visit: &mut dyn FnMut(StoredSession)) -> Result<()> {
        let mut stmt = self.conn.prepare(
            "SELECT doc_id, canonical_id, id, agent, title, title_src, cwd, start_ts, end_ts, msgs,
                    raw_chars, tokens, source_path, raw_md_path, prompts_json, asst_tail_json,
                    conclusions_json, artifacts_json, tags_json, entities_json, wiki_pages_json, content_hash
             FROM sessions ORDER BY end_ts DESC, canonical_id ASC",
        )?;
        if !keep_tail && rayon::current_thread_index().is_none() {
            return Ok(visit_view_batches(stmt.query([])?, visit)?);
        }
        for row in stmt.query_map([], |r| decode_session(r, keep_tail))? {
            visit(row?);
        }
        Ok(())
    }

    /// Load ONLY matched candidate sessions by integer `doc_id`, in batches of up to 500 IDs.
    pub fn load_sessions_by_doc_ids(&self, doc_ids: &[i64]) -> Result<HashMap<i64, StoredSession>> {
        let mut map = HashMap::with_capacity(doc_ids.len());
        self.visit_sessions_by_doc_ids(doc_ids, |s| {
            map.insert(s.doc_id, s);
        })?;
        Ok(map)
    }

    pub(crate) fn visit_sessions_by_doc_ids(
        &self,
        doc_ids: &[i64],
        mut visit: impl FnMut(StoredSession),
    ) -> Result<()> {
        if doc_ids.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare_cached(
                "SELECT doc_id, canonical_id, id, agent, title, title_src, cwd, start_ts, end_ts, msgs,
                        raw_chars, tokens, source_path, raw_md_path, prompts_json, asst_tail_json,
                        conclusions_json, artifacts_json, tags_json, entities_json, wiki_pages_json, content_hash
                 FROM sessions WHERE doc_id IN (SELECT value FROM json_each(?1))",
        )?;
        for chunk in doc_ids.chunks(500) {
            let rows = stmt.query_map([serde_json::to_string(chunk)?], row_to_stored_session)?;
            for r in rows {
                visit(r?);
            }
        }
        Ok(())
    }

    pub fn get_session_by_id_or_prefix(&self, id_or_prefix: &str) -> Result<Option<StoredSession>> {
        let q = id_or_prefix.trim();
        if q.is_empty() {
            return Ok(None);
        }
        // 1. Exact canonical_id match (guaranteed unique across clients)
        let exact_canon: Option<StoredSession> = self
            .conn
            .query_row(
                "SELECT doc_id, canonical_id, id, agent, title, title_src, cwd, start_ts, end_ts, msgs,
                        raw_chars, tokens, source_path, raw_md_path, prompts_json, asst_tail_json,
                        conclusions_json, artifacts_json, tags_json, entities_json, wiki_pages_json, content_hash
                 FROM sessions WHERE canonical_id = ?1",
                params![q],
                row_to_stored_session,
            )
            .optional()?;
        if exact_canon.is_some() {
            return Ok(exact_canon);
        }
        // 2. Exact bare `id` match — ONLY return if unambiguous (reject cross-client bare-id collisions!)
        let mut bare_stmt = self.conn.prepare(
            "SELECT doc_id, canonical_id, id, agent, title, title_src, cwd, start_ts, end_ts, msgs,
                    raw_chars, tokens, source_path, raw_md_path, prompts_json, asst_tail_json,
                    conclusions_json, artifacts_json, tags_json, entities_json, wiki_pages_json, content_hash
             FROM sessions WHERE id = ?1 LIMIT 2",
        )?;
        let mut bare_matches = Vec::new();
        for r in bare_stmt.query_map(params![q], row_to_stored_session)? {
            bare_matches.push(r?);
        }
        if bare_matches.len() == 1 {
            return Ok(Some(bare_matches.remove(0)));
        }
        if bare_matches.len() > 1 {
            return Ok(None);
        }
        // 3. Unique prefix match — escape LIKE metacharacters and use UNION so both indexes are eligible.
        let like = format!("{}%", escape_like(q));
        let mut stmt = self.conn.prepare(
            "SELECT doc_id, canonical_id, id, agent, title, title_src, cwd, start_ts, end_ts, msgs,
                    raw_chars, tokens, source_path, raw_md_path, prompts_json, asst_tail_json,
                    conclusions_json, artifacts_json, tags_json, entities_json, wiki_pages_json, content_hash
             FROM (
                 SELECT * FROM sessions WHERE id LIKE ?1 ESCAPE '\\'
                 UNION
                 SELECT * FROM sessions WHERE canonical_id LIKE ?1 ESCAPE '\\'
             ) LIMIT 2",
        )?;
        let mut matches = Vec::new();
        for r in stmt.query_map(params![like], row_to_stored_session)? {
            matches.push(r?);
        }
        if matches.len() == 1 {
            Ok(Some(matches.remove(0)))
        } else {
            Ok(None)
        }
    }

    pub fn load_topics(&self, include_archives: bool) -> Result<Vec<TopicPageMeta>> {
        let sql = if include_archives {
            "SELECT slug, title, file_path, sessions_json, related_json, payload_chars,
                    payload_tokens, covered_chars, covered_tokens, read_hint, is_archive
             FROM topic_pages ORDER BY is_archive ASC, covered_tokens DESC, slug ASC"
        } else {
            "SELECT slug, title, file_path, sessions_json, related_json, payload_chars,
                    payload_tokens, covered_chars, covered_tokens, read_hint, is_archive
             FROM topic_pages WHERE is_archive = 0 ORDER BY covered_tokens DESC, slug ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            Ok(TopicPageMeta {
                slug: r.get(0)?,
                title: r.get(1)?,
                file_path: r.get(2)?,
                sessions: parse_json_col(r, 3)?,
                related_topics: parse_json_col(r, 4)?,
                payload_chars: r.get::<_, i64>(5)? as usize,
                payload_tokens: r.get::<_, i64>(6)? as usize,
                covered_chars: r.get::<_, i64>(7)? as usize,
                covered_tokens: r.get::<_, i64>(8)? as usize,
                read_hint: r.get(9)?,
                is_archive: r.get::<_, i64>(10)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn find_topic(&self, query: &str) -> Result<Option<TopicPageMeta>> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Ok(None);
        }
        let topics = self.load_topics(true)?;
        if let Some(t) = topics
            .iter()
            .find(|t| t.slug.to_lowercase() == q || t.title.to_lowercase() == q)
        {
            return Ok(Some(t.clone()));
        }
        Ok(topics
            .into_iter()
            .find(|t| t.slug.to_lowercase().contains(&q) || t.title.to_lowercase().contains(&q)))
    }

    pub fn related_entities(&self, entity: &str, limit: usize) -> Result<Vec<GraphEdge>> {
        let q = entity.trim().to_lowercase();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let like = format!("%{}%", escape_like(&q));
        let mut stmt = self.conn.prepare(
            "SELECT source, target, weight, sessions_json FROM entity_edges
             WHERE lower(source) = ?1 OR lower(target) = ?1
                OR lower(source) LIKE ?2 ESCAPE '\\' OR lower(target) LIKE ?2 ESCAPE '\\'
             ORDER BY weight DESC, source ASC, target ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![q, like, limit as i64], |r| {
            Ok(GraphEdge {
                source: r.get(0)?,
                target: r.get(1)?,
                weight: r.get::<_, i64>(2)? as usize,
                sessions: parse_json_col(r, 3)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Per-file cached secret flag (`has_secrets`, never plaintext!) keyed by `dep_sig` so unchanged
    /// clean files are skipped while secret-bearing files are re-scanned in memory on demand.
    pub fn load_file_secret_cache(&self) -> Result<HashMap<String, (String, bool)>> {
        let mut map = HashMap::new();
        let has_tbl: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='file_secret_cache'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !has_tbl {
            return Ok(map);
        }
        if table_has_column(&self.conn, "file_secret_cache", "has_secrets")? {
            let mut stmt = self
                .conn
                .prepare("SELECT path, dep_sig, has_secrets FROM file_secret_cache")?;
            let rows = stmt.query_map([], |r| {
                let path: String = r.get(0)?;
                let dep_sig: String = r.get(1)?;
                let has_secrets: i64 = r.get(2)?;
                Ok((path, dep_sig, has_secrets != 0))
            })?;
            for r in rows {
                let (p, sig, flag) = r?;
                map.insert(p, (sig, flag));
            }
        } else if table_has_column(&self.conn, "file_secret_cache", "secrets_json")? {
            let mut stmt = self
                .conn
                .prepare("SELECT path, dep_sig, secrets_json FROM file_secret_cache")?;
            let rows = stmt.query_map([], |r| {
                let path: String = r.get(0)?;
                let dep_sig: String = r.get(1)?;
                let secrets: Vec<String> = parse_json_col(r, 2)?;
                Ok((path, dep_sig, !secrets.is_empty()))
            })?;
            for r in rows {
                let (p, sig, flag) = r?;
                map.insert(p, (sig, flag));
            }
        }
        Ok(map)
    }

    pub fn upsert_file_secret_cache(&mut self, entries: &[(String, String, bool)]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut ins = tx.prepare(
                "INSERT INTO file_secret_cache (path, dep_sig, has_secrets)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(path) DO UPDATE SET
                   dep_sig = excluded.dep_sig,
                   has_secrets = excluded.has_secrets
                 WHERE dep_sig IS NOT excluded.dep_sig OR has_secrets IS NOT excluded.has_secrets",
            )?;
            for (path, sig, has_secrets) in entries {
                let flag: i64 = if *has_secrets { 1 } else { 0 };
                ins.execute(params![path, sig, flag])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn has_legacy_plaintext_secret_cache(&self) -> Result<bool> {
        if !table_has_column(&self.conn, "file_secret_cache", "secrets_json")? {
            return Ok(false);
        }
        let mut stmt = self
            .conn
            .prepare("SELECT secrets_json FROM file_secret_cache")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            let sec_json = r?;
            let non_empty = serde_json::from_str::<Vec<String>>(&sec_json)
                .map(|v| !v.is_empty())
                .unwrap_or_else(|_| !sec_json.trim().is_empty() && sec_json.trim() != "[]");
            if non_empty {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Scrub legacy plaintext `file_secret_cache.secrets_json` from an existing DB (e.g. migration backup).
    /// Drops the legacy table, vacuums, and removes SQLite sidecar files so no plaintext lingers on disk.
    pub fn scrub_legacy_secret_cache_at_path(db_path: &Path) -> Result<bool> {
        if !db_path.exists() {
            return Ok(false);
        }
        let scrubbed = {
            let conn = Connection::open(db_path).with_context(|| {
                format!(
                    "failed to open sqlite db for scrubbing at {}",
                    db_path.display()
                )
            })?;
            if !table_has_column(&conn, "file_secret_cache", "secrets_json")? {
                false
            } else {
                conn.execute_batch(
                    "PRAGMA busy_timeout = 5000;
                     PRAGMA secure_delete = ON;
                     PRAGMA journal_mode = DELETE;
                     DELETE FROM file_secret_cache;
                     DROP TABLE IF EXISTS file_secret_cache;
                     VACUUM;",
                )?;
                true
            }
        };
        if scrubbed {
            for suffix in ["-wal", "-shm", "-journal"] {
                let sidecar = PathBuf::from(format!("{}{suffix}", db_path.display()));
                if sidecar.exists() {
                    let _ = fs::remove_file(&sidecar);
                }
            }
        }
        Ok(scrubbed)
    }

    /// Audit ALL persisted tables (`sessions`, `source_records`, `entity_edges`, `topic_pages`,
    /// `sessions_fts`, search projections, and legacy `file_secret_cache.secrets_json`) for leaks.
    /// Optionally also checks against a collected `Redactor` secret set.
    pub fn scan_db_for_leaks(&self) -> Result<(usize, Vec<DbLeakEntry>)> {
        self.scan_db_for_leaks_with_redactor(None)
    }

    pub fn scan_db_for_leaks_with_redactor(
        &self,
        redactor: Option<&Redactor>,
    ) -> Result<(usize, Vec<DbLeakEntry>)> {
        let mut checked = 0usize;
        let mut leaks = Vec::new();
        let scan_blob = |blob: &str| -> Vec<String> {
            match redactor {
                Some(r) => r.scan_with_collected(blob),
                None => Redactor::scan(blob),
            }
        };
        // JSON escapes can turn a trailing newline into part of a value or
        // hide a quoted value. Scan the same message boundaries used at ingest.
        let scan_messages = |encoded: &str| -> Vec<String> {
            match serde_json::from_str::<Vec<String>>(encoded) {
                Ok(messages) => messages.iter().flat_map(|text| scan_blob(text)).collect(),
                Err(_) => scan_blob(encoded),
            }
        };

        // Keep SQLite on the reader thread. Bound both the number of rows
        // and the encoded payload. Oversized rows run in a batch of one.
        struct AuditRow {
            table: &'static str,
            cid: String,
            metadata: String,
            prompts: String,
            replies: String,
        }
        let mut batch = Vec::new();
        let mut bytes = 0;
        let mut flush = |rows: &mut Vec<AuditRow>| {
            let findings: Vec<_> = rows
                .par_drain(..)
                .map(|row| {
                    let mut hits = scan_blob(&row.metadata);
                    hits.extend(scan_messages(&row.prompts));
                    hits.extend(scan_messages(&row.replies));
                    (!hits.is_empty()).then(|| (format!("db:{}/{}", row.table, row.cid), hits))
                })
                .collect();
            // An indexed parallel iterator preserves the original SQL order.
            leaks.extend(findings.into_iter().flatten());
        };
        let mut enqueue = |row: AuditRow| {
            let size = row.cid.len() + row.metadata.len() + row.prompts.len() + row.replies.len();
            if !batch.is_empty() && (batch.len() == 64 || bytes + size > 2 * 1024 * 1024) {
                flush(&mut batch);
                bytes = 0;
            }
            batch.push(row);
            bytes += size;
            checked += 1;
        };

        let mut stmt = self.conn.prepare(
            "SELECT canonical_id, id, title, cwd, source_path, raw_md_path,
                    prompts_json, asst_tail_json, conclusions_json, artifacts_json,
                    tags_json, entities_json, wiki_pages_json
             FROM sessions",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, String>(11)?,
                r.get::<_, String>(12)?,
            ))
        })?;
        for row in rows {
            let (cid, id, title, cwd, sp, rmp, p, a, c, art, tags, ents, pages) = row?;
            enqueue(AuditRow {
                table: "sessions",
                cid,
                metadata: format!(
                    "{id}\n{title}\n{cwd}\n{sp}\n{rmp}\n{c}\n{art}\n{tags}\n{ents}\n{pages}"
                ),
                prompts: p,
                replies: a,
            });
        }

        let mut sr_stmt = self.conn.prepare(
            "SELECT source_path, canonical_id, native_id, title, cwd, prompts_json, asst_json
             FROM source_records",
        )?;
        let sr_rows = sr_stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        for row in sr_rows {
            let (sp, cid, nid, title, cwd, p, a) = row?;
            enqueue(AuditRow {
                table: "source_records",
                cid,
                metadata: format!("{sp}\n{nid}\n{title}\n{cwd}"),
                prompts: p,
                replies: a,
            });
        }
        flush(&mut batch);

        let mut edge_stmt = self
            .conn
            .prepare("SELECT source, target, sessions_json FROM entity_edges")?;
        let edge_rows = edge_stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in edge_rows {
            let (src, dst, sjs) = row?;
            checked += 1;
            let blob = format!("{src}\n{dst}\n{sjs}");
            let hits = scan_blob(&blob);
            if !hits.is_empty() {
                leaks.push((format!("db:entity_edges/{src}->{dst}"), hits));
            }
        }

        let mut tp_stmt = self.conn.prepare(
            "SELECT slug, title, file_path, sessions_json, related_json FROM topic_pages",
        )?;
        let tp_rows = tp_stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in tp_rows {
            let (slug, title, fp, sjs, rjs) = row?;
            checked += 1;
            let blob = format!("{slug}\n{title}\n{fp}\n{sjs}\n{rjs}");
            let hits = scan_blob(&blob);
            if !hits.is_empty() {
                leaks.push((format!("db:topic_pages/{slug}"), hits));
            }
        }

        // Search indexes hold derived copies. Check their content independently
        // without counting the original sessions twice.
        if table_has_column(&self.conn, "search_projection_v1", "data")? {
            let mut stmt = self.conn.prepare(
                "SELECT doc_id,CAST(data AS BLOB) FROM search_projection_v1 WHERE length(data)>0",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id = row.get(0)?;
                let data = row.get_ref(1)?.as_blob()?;
                let hits = scan_blob(&crate::recall::projection_audit_text(id, data));
                if !hits.is_empty() {
                    leaks.push((format!("db:search_projection_v1/{id}"), hits));
                }
            }
        }

        let mut fstmt = self.conn.prepare(
            "SELECT s.canonical_id, f.title_tok, f.tags_tok, f.prompts_tok, f.conclusions_tok, f.artifacts_tok, f.body_tok
             FROM sessions_fts f JOIN sessions s ON s.doc_id = f.rowid",
        )?;
        let frows = fstmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;
        for row in frows {
            let (cid, t1, t2, t3, t4, t5, t6) = row?;
            let blob = format!("{t1} {t2} {t3} {t4} {t5} {t6}");
            let hits = scan_blob(&blob);
            if !hits.is_empty() {
                leaks.push((format!("db:sessions_fts/{cid}"), hits));
            }
        }

        // Legacy live databases and migration backups predate the chunk index.
        if table_has_column(&self.conn, "session_chunks", "chunk_id")? {
            let mut cfstmt = self.conn.prepare(
                "SELECT s.canonical_id, c.role, c.msg_idx, c.char_start, f.body_tok
                 FROM session_chunks c
                 JOIN sessions_fts f ON f.rowid = -c.chunk_id
                 JOIN sessions s ON s.doc_id = c.doc_id",
            )?;
            let cfrows = cfstmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            for row in cfrows {
                let (cid, role, msg_idx, char_start, body_tok) = row?;
                checked += 1;
                let hits = scan_blob(&body_tok);
                if !hits.is_empty() {
                    leaks.push((
                        format!("db:session_chunks/{cid}/{role}#{msg_idx}:{char_start}"),
                        hits,
                    ));
                }
            }
        }

        // Audit legacy `file_secret_cache.secrets_json` (never emit plaintext secret values!).
        if table_has_column(&self.conn, "file_secret_cache", "secrets_json")? {
            let mut fsc_stmt = self
                .conn
                .prepare("SELECT path, secrets_json FROM file_secret_cache")?;
            let fsc_rows =
                fsc_stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in fsc_rows {
                let (path, sec_json) = row?;
                checked += 1;
                let has_entries = serde_json::from_str::<Vec<String>>(&sec_json)
                    .map(|v| !v.is_empty())
                    .unwrap_or_else(|_| !sec_json.trim().is_empty() && sec_json.trim() != "[]");
                let mut cats = scan_blob(&sec_json);
                if has_entries || !cats.is_empty() {
                    if !cats.iter().any(|c| c == "legacy_plaintext_secret_cache") {
                        cats.push("legacy_plaintext_secret_cache".to_string());
                    }
                    leaks.push((format!("db:file_secret_cache/{path}"), cats));
                }
            }
        }

        Ok((checked, leaks))
    }
}

const WINDOW: usize = 12_000;
const OVERLAP: usize = 200;

fn fts_fields(s: &CleanSession, labels: String) -> (usize, [String; 6]) {
    let conclusions: Vec<_> = s.conclusions.iter().map(|c| c.text.as_str()).collect();
    let artifacts: Vec<_> = s.artifacts.iter().map(|a| a.value.as_str()).collect();
    let assistant = s.asst.join("\n");
    let total = assistant.chars().count();
    let body = if total > 2 * WINDOW {
        let head: String = assistant.chars().take(WINDOW).collect();
        let tail: String = assistant.chars().skip(total - WINDOW).collect();
        format!("{head}\n...\n{tail}")
    } else {
        assistant
    };
    (
        total,
        [
            s.title.clone(),
            labels,
            s.prompts.join("\n"),
            conclusions.join("\n"),
            artifacts.join(" "),
            body,
        ],
    )
}

pub(crate) fn session_samples(s: &CleanSession) -> (Vec<String>, Vec<String>) {
    let tail = &s.asst[s.asst.len().saturating_sub(4)..];
    (
        sample_prompts(&s.prompts, 16),
        tail.iter().map(|a| clip_str(a, 1200)).collect(),
    )
}

fn upsert_sessions_in_tx(
    tx: &rusqlite::Transaction<'_>,
    sessions: &[(CleanSession, String, Vec<String>)],
    inserting: bool,
) -> Result<Vec<i64>> {
    let mut ids = Vec::new();
    if sessions.is_empty() {
        return Ok(ids);
    }
    if inserting {
        ids.reserve_exact(sessions.len());
    }
    let mut upsert_sess = tx.prepare(
        "INSERT INTO sessions (
            canonical_id, id, agent, title, title_src, cwd, start_ts, end_ts, msgs, raw_chars, tokens,
            source_path, raw_md_path, prompts_json, asst_tail_json, conclusions_json,
            artifacts_json, tags_json, entities_json, wiki_pages_json, content_hash
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
            ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21
        )
        ON CONFLICT(canonical_id) DO UPDATE SET
            id = excluded.id,
            agent = excluded.agent,
            title = excluded.title,
            title_src = excluded.title_src,
            cwd = excluded.cwd,
            start_ts = excluded.start_ts,
            end_ts = excluded.end_ts,
            msgs = excluded.msgs,
            raw_chars = excluded.raw_chars,
            tokens = excluded.tokens,
            source_path = excluded.source_path,
            raw_md_path = excluded.raw_md_path,
            prompts_json = excluded.prompts_json,
            asst_tail_json = excluded.asst_tail_json,
            conclusions_json = excluded.conclusions_json,
            artifacts_json = excluded.artifacts_json,
            tags_json = excluded.tags_json,
            entities_json = excluded.entities_json,
            wiki_pages_json = excluded.wiki_pages_json,
            content_hash = excluded.content_hash",
    )?;
    for (s, raw_md_path, wiki_pages) in sessions {
        let (prompts_sample, asst_tail) = session_samples(s);

        upsert_sess.execute(params![
            s.canonical_id,
            s.id,
            s.agent,
            s.title,
            s.title_src,
            s.cwd,
            s.start,
            s.end,
            s.msgs as i64,
            s.raw_chars as i64,
            s.tokens as i64,
            s.source_path,
            raw_md_path,
            serde_json::to_string(&prompts_sample)?,
            serde_json::to_string(&asst_tail)?,
            serde_json::to_string(&s.conclusions)?,
            serde_json::to_string(&s.artifacts)?,
            serde_json::to_string(&s.tags)?,
            serde_json::to_string(&s.entities)?,
            serde_json::to_string(wiki_pages)?,
            s.content_hash,
        ])?;
        if inserting {
            // AUTOINCREMENT survives deletion of the last row.
            ids.push(tx.last_insert_rowid());
        }
    }
    Ok(ids)
}

// The weighted index already covers both assistant windows. Borrow the
// missing middle, overlapping the seams for split identifiers. Offsets are
// character positions within a single message, even for multi-byte text.
fn middle_chunks(
    s: &CleanSession,
    total: usize,
) -> impl Iterator<Item = (usize, usize, usize, &str)> {
    let mut base = 0usize;
    s.asst.iter().enumerate().flat_map(move |(msg_idx, text)| {
        let len = text.chars().count();
        let from = (WINDOW - OVERLAP).saturating_sub(base);
        let to = (total - WINDOW + OVERLAP).saturating_sub(base).min(len);
        base += len + 1; // newline between joined messages
        let byte = |n: usize| {
            if n == len {
                text.len()
            } else {
                text.char_indices().nth(n).unwrap().0
            }
        };
        let middle = if from < to {
            &text[byte(from)..byte(to)]
        } else {
            ""
        };
        chunk_text_slices(middle, 4_000, OVERLAP)
            .into_iter()
            .map(move |(start, end, slice)| (msg_idx, from + start, from + end, slice))
    })
}

pub(crate) fn fts_compatible(tx: &rusqlite::Connection) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT count(*)=2 FROM sqlite_schema WHERE type='table' AND
            (name='sessions_fts_docsize' OR (name='sessions_fts' AND sql=?1))",
        [concat!(
            "CREATE VIRTUAL TABLE sessions_fts ",
            fts_definition!()
        )],
        |r| r.get::<_, bool>(0),
    )
}

fn write_fts(
    tx: &rusqlite::Transaction<'_>,
    sessions: &[(CleanSession, String, Vec<String>)],
    tokenizer: &Tokenizer,
    empty: bool,
    ids: Vec<i64>,
) -> Result<()> {
    if sessions.is_empty() {
        return Ok(());
    }
    debug_assert!(ids.is_empty() || (empty && ids.len() == sessions.len()));
    use crate::recall::frequencies as freq;
    // Only a brand new, ordered archive with the expected tokenizer and
    // document-size table qualifies. An existing archive is never rewritten.
    let collect = (freq::MIN_SIZE..=freq::MAX_SIZE).contains(&ids.len())
        && ids.iter().copied().eq(1_i64..=ids.len() as i64)
        && fts_compatible(tx)?;
    let lexicon = std::sync::OnceLock::new();
    let mut weights = Vec::with_capacity(if collect { ids.len() } else { 0 });
    let mut inserted = ids.into_iter();
    let mut get_doc_id = tx.prepare("SELECT doc_id FROM sessions WHERE canonical_id = ?1")?;
    let mut del_fts = tx.prepare("DELETE FROM sessions_fts WHERE rowid = ?1")?;
    let mut ins_fts = tx.prepare(
        "INSERT INTO sessions_fts (
            rowid, title_tok, tags_tok, prompts_tok, conclusions_tok, artifacts_tok, body_tok
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    let mut del_chunk_fts = tx.prepare(DELETE_CHUNK_TOKENS)?;
    let mut del_chunks = tx.prepare("DELETE FROM session_chunks WHERE doc_id = ?1")?;
    let mut ins_chunk = tx.prepare(
        "INSERT INTO session_chunks (doc_id, role, msg_idx, char_start, char_end)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    let mut ins_chunk_fts =
        tx.prepare("INSERT INTO sessions_fts (rowid, body_tok) VALUES (-?1, ?2)")?;

    const SINGLE_LIMIT: usize = 128 * 1024;

    enum Middle {
        None,
        Prepared(Vec<(usize, usize, usize, usize)>),
        Stream(usize),
    }
    struct Tokens {
        rows: Vec<([usize; 6], Middle)>,
        weights: Vec<freq::Row>,
        values: Vec<String>,
    }

    let prepare = |batch: &[(CleanSession, String, Vec<String>)]| {
        let fields: Vec<_> = batch
            .iter()
            .map(|(s, _, _)| {
                let labels = format!("{} {}", s.tags.join(" "), s.entities.join(" "));
                fts_fields(s, labels)
            })
            .collect();
        let mut slots = HashMap::new();
        let mut texts = Vec::new();
        let mut intern = |text| {
            *slots.entry(text).or_insert_with(|| {
                texts.push(text);
                texts.len() - 1
            })
        };
        let rows: Vec<_> = fields
            .iter()
            .zip(batch)
            .map(|((total, columns), (session, _, _))| {
                let columns = columns.each_ref().map(|field| intern(field.as_str()));
                // Share this batch's tokenization queue with bounded middle
                // fragments. Large transcripts still stream one slice at a time.
                let middle = if *total <= 2 * WINDOW {
                    Middle::None
                } else if *total > SINGLE_LIMIT {
                    Middle::Stream(*total)
                } else {
                    Middle::Prepared(
                        middle_chunks(session, *total)
                            .map(|(msg, start, end, text)| (msg, start, end, intern(text)))
                            .collect(),
                    )
                };
                (columns, middle)
            })
            .collect();
        let tokenize = |field: &&str| safe_fts_tokens(tokenizer, field);
        let tokens: Vec<_> = if batch.len() == 1 && texts.len() <= 6 {
            texts.iter().map(tokenize).collect()
        } else {
            texts.par_iter().map(tokenize).collect()
        };
        let weights = if collect {
            let lex = lexicon.get_or_init(|| {
                freq::Lexicon::select(
                    rows.iter()
                        .flat_map(|(idx, _)| idx.iter().map(|&i| tokens[i].as_str())),
                )
            });
            lex.rows(&tokens, rows.iter().map(|(idx, _)| *idx))
        } else {
            vec![]
        };
        Tokens {
            weights,
            rows,
            values: tokens,
        }
    };
    let mut write = |batch: &[(CleanSession, String, Vec<String>)], tokens: Tokens| -> Result<()> {
        weights.extend(tokens.weights);
        for ((s, _, _), (positions, middle)) in batch.iter().zip(tokens.rows) {
            let doc_id = match inserted.next() {
                Some(id) => id,
                None => {
                    get_doc_id.query_row(params![s.canonical_id], |row| row.get::<_, i64>(0))?
                }
            };
            if !empty {
                del_fts.execute(params![doc_id])?;
                del_chunk_fts.execute(params![doc_id])?;
                del_chunks.execute(params![doc_id])?;
            }
            let [title, labels, prompts, conclusions, artifacts, body] =
                positions.map(|i| tokens.values[i].as_str());
            ins_fts.execute(params![
                doc_id,
                title,
                labels,
                prompts,
                conclusions,
                artifacts,
                body
            ])?;

            let mut add = |msg: usize, start: usize, end: usize, text: &str| -> Result<()> {
                if !text.is_empty() {
                    ins_chunk.execute(params![
                        doc_id,
                        "assistant",
                        msg as i64,
                        start as i64,
                        end as i64,
                    ])?;
                    ins_chunk_fts.execute(params![tx.last_insert_rowid(), text])?;
                }
                Ok(())
            };
            match middle {
                Middle::None => {}
                Middle::Prepared(chunks) => {
                    for (msg, start, end, pos) in chunks {
                        add(msg, start, end, &tokens.values[pos])?;
                    }
                }
                Middle::Stream(total) => {
                    for (msg, start, end, slice) in middle_chunks(s, total) {
                        add(msg, start, end, &safe_fts_tokens(tokenizer, slice))?;
                    }
                }
            }
        }
        Ok(())
    };

    // Pipeline adjacent batches without sending the SQLite connection to
    // another thread. The scope joins on errors, with only two batches in
    // flight. Keep the previous 32 x 32 Ki-character bound but let a
    // longer conversation borrow room from shorter ones. Very large
    // records stay isolated so two of them are never materialized at once.
    let batch_len = |rows: &[(CleanSession, String, Vec<String>)]| {
        let mut chars = 0usize;
        rows.iter()
            .take(32)
            .take_while(|(s, _, _)| {
                chars = chars.saturating_add(s.raw_chars);
                chars <= 1024 * 1024
            })
            .count()
            .max(1)
    };
    for group in
        sessions.chunk_by(|a, b| a.0.raw_chars <= SINGLE_LIMIT && b.0.raw_chars <= SINGLE_LIMIT)
    {
        let (mut current, mut rest) = group.split_at(batch_len(group));
        let mut ready = prepare(current);
        while !rest.is_empty() {
            let (batch, tail) = rest.split_at(batch_len(rest));
            let mut next = None;
            rayon::in_place_scope(|scope| {
                scope.spawn(|_| next = Some(prepare(batch)));
                write(current, ready)
            })?;
            ready = next.expect("scoped tokenization finished");
            current = batch;
            rest = tail;
        }
        write(current, ready)?;
    }
    if let Some(lex) = lexicon.get() {
        lex.save(tx, &weights)?;
    }
    Ok(())
}

fn table_has_column(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    for r in rows {
        if r? == col {
            return Ok(true);
        }
    }
    Ok(false)
}

fn open_immutable_uri(db_path: &Path) -> Result<Connection> {
    let raw = db_path.to_string_lossy();
    let mut uri = String::with_capacity(raw.len() + 32);
    uri.push_str("file:");
    // A POSIX path may start with // even when the first component is a
    // local directory. Give SQLite an explicit empty URI authority.
    #[cfg(unix)]
    if raw.starts_with("//") {
        uri.push_str("//");
    }
    for c in raw.chars() {
        match c {
            '?' => uri.push_str("%3F"),
            '#' => uri.push_str("%23"),
            '%' => uri.push_str("%25"),
            _ => uri.push(c),
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| {
        format!(
            "failed to open archive database read-only at {}",
            db_path.display()
        )
    })?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    Ok(conn)
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

fn parse_json_col<T: DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    col_idx: usize,
) -> rusqlite::Result<T> {
    // Borrow the column for the duration of deserialization. Only the
    // decoded fields need to outlive SQLite's current row.
    parse_json_value(row.get_ref(col_idx)?, col_idx)
}

fn parse_json_value<T: DeserializeOwned>(
    value: ValueRef<'_>,
    col_idx: usize,
) -> rusqlite::Result<T> {
    let s = value.as_str().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(col_idx, value.data_type(), Box::new(e))
    })?;
    serde_json::from_str(s).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(col_idx, rusqlite::types::Type::Text, Box::new(e))
    })
}

pub(crate) fn row_to_source_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<SourceRecordRow> {
    Ok(SourceRecordRow {
        source_path: r.get(0)?,
        canonical_id: r.get(1)?,
        native_id: r.get(2)?,
        agent: r.get(3)?,
        source_priority: r.get::<_, i64>(4)? as u8,
        msgs: r.get::<_, i64>(5)? as usize,
        raw_chars: r.get::<_, i64>(6)? as usize,
        title: r.get(7)?,
        title_src: r.get(8)?,
        cwd: r.get(9)?,
        start: r.get(10)?,
        end: r.get(11)?,
        prompts: parse_json_col(r, 12)?,
        asst: parse_json_col(r, 13)?,
        timeline: parse_json_col(r, 14)?,
        truncated_messages: r.get(15)?,
        unsupported_messages: r.get(16)?,
    })
}

// Deserialize as a string, not arbitrary JSON, to preserve malformed-row
// errors. A Vec of this zero-sized type retains no preview bytes.
struct CheckedText;

impl<'de> serde::de::Visitor<'de> for CheckedText {
    type Value = Self;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a string")
    }

    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self, E> {
        Ok(Self)
    }
}

impl<'de> serde::Deserialize<'de> for CheckedText {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_string(Self)
    }
}

fn row_to_stored_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredSession> {
    decode_session(r, true)
}

fn decode_session(r: &rusqlite::Row<'_>, keep_tail: bool) -> rusqlite::Result<StoredSession> {
    let mut session = session_header(r)?;
    session_fields(&mut session, keep_tail, session_columns(r)?)?;
    session.content_hash = r.get(21)?;
    Ok(session)
}

fn session_header(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredSession> {
    Ok(StoredSession {
        doc_id: r.get(0)?,
        canonical_id: r.get(1)?,
        id: r.get(2)?,
        agent: r.get(3)?,
        title: r.get(4)?,
        title_src: r.get(5)?,
        cwd: r.get(6)?,
        start: r.get(7)?,
        end: r.get(8)?,
        msgs: r.get::<_, i64>(9)? as usize,
        raw_chars: r.get::<_, i64>(10)? as usize,
        tokens: r.get::<_, i64>(11)? as usize,
        source_path: r.get(12)?,
        raw_md_path: r.get(13)?,
        prompts: Vec::new(),
        asst_tail: Vec::new(),
        conclusions: Vec::new(),
        artifacts: Vec::new(),
        tags: Vec::new(),
        entities: Vec::new(),
        wiki_pages: Vec::new(),
        content_hash: String::new(),
    })
}

fn session_columns<'a>(r: &'a rusqlite::Row<'_>) -> rusqlite::Result<[ValueRef<'a>; 7]> {
    let mut columns = [ValueRef::Null; 7];
    for (i, value) in columns.iter_mut().enumerate() {
        *value = r.get_ref(14 + i)?;
    }
    Ok(columns)
}

fn session_fields(
    session: &mut StoredSession,
    keep_tail: bool,
    columns: [ValueRef<'_>; 7],
) -> rusqlite::Result<()> {
    session.prompts = parse_json_value(columns[0], 14)?;
    if keep_tail {
        session.asst_tail = parse_json_value(columns[1], 15)?;
    } else {
        parse_json_value::<Vec<CheckedText>>(columns[1], 15)?;
    }
    session.conclusions = parse_json_value(columns[2], 16)?;
    session.artifacts = parse_json_value(columns[3], 17)?;
    session.tags = parse_json_value(columns[4], 18)?;
    session.entities = parse_json_value(columns[5], 19)?;
    session.wiki_pages = parse_json_value(columns[6], 20)?;
    Ok(())
}

// Only the JSON columns leave the reader as encoded bytes. Bound each
// buffer by both rows and bytes, and leave oversized records on the reader.
#[derive(Default)]
struct ViewBatch {
    bytes: Vec<u8>,
    rows: Vec<(StoredSession, Option<[usize; 8]>)>,
}

impl ViewBatch {
    fn buffer(&mut self, fields: [ValueRef<'_>; 7]) -> Option<[usize; 8]> {
        let mut ends = [self.bytes.len(); 8];
        for (i, value) in fields.into_iter().enumerate() {
            let ValueRef::Text(text) = value else {
                return None;
            };
            if self.bytes.len() + text.len() > 512 * 1024 {
                return None;
            }
            self.bytes.extend_from_slice(text);
            ends[i + 1] = self.bytes.len();
        }
        Some(ends)
    }

    fn read(&mut self, rows: &mut rusqlite::Rows<'_>) -> rusqlite::Result<bool> {
        self.bytes.clear();
        while self.rows.len() < 256 {
            let Some(row) = rows.next()? else {
                return Ok(true);
            };
            let mut session = session_header(row)?;
            let fields = session_columns(row)?;
            let hash = row.get(21);
            let ends = if hash.is_ok() {
                self.buffer(fields)
            } else {
                None
            };
            if ends.is_none() {
                // Keep field validation in SQL order even on a bad hash.
                session_fields(&mut session, false, fields)?;
            }
            session.content_hash = hash?;
            self.rows.push((session, ends));
            if ends.is_none() {
                break;
            }
        }
        Ok(false)
    }

    fn decode(&mut self) -> rusqlite::Result<()> {
        for (session, ends) in &mut self.rows {
            if let Some(pos) = ends {
                let fields =
                    std::array::from_fn(|i| ValueRef::Text(&self.bytes[pos[i]..pos[i + 1]]));
                session_fields(session, false, fields)?;
            }
        }
        Ok(())
    }
}

fn visit_view_batches(
    mut rows: rusqlite::Rows<'_>,
    visit: &mut dyn FnMut(StoredSession),
) -> rusqlite::Result<()> {
    let mut current = ViewBatch::default();
    let mut next = ViewBatch::default();
    let mut state = current.read(&mut rows);
    loop {
        // Step SQLite on the caller's thread. Surface each read error only
        // after all earlier rows have passed validation in the same order.
        let upcoming = if matches!(state, Ok(false)) {
            let mut decoded = Ok(());
            let following = rayon::in_place_scope(|scope| {
                scope.spawn(|_| decoded = current.decode());
                next.read(&mut rows)
            });
            decoded?;
            following
        } else {
            current.decode()?;
            Ok(true)
        };
        for (session, _) in current.rows.drain(..) {
            visit(session);
        }
        if state? {
            return Ok(());
        }
        state = upcoming;
        std::mem::swap(&mut current, &mut next);
    }
}

pub(crate) fn sample_prompts(prompts: &[String], max_n: usize) -> Vec<String> {
    if prompts.len() <= max_n {
        return prompts.iter().map(|p| clip_str(p, 800)).collect();
    }
    let step = (prompts.len() - 1) as f64 / (max_n - 1) as f64;
    (0..max_n)
        .map(|i| clip_str(&prompts[(i as f64 * step).round() as usize], 800))
        .collect()
}

pub fn clip_str(s: &str, max_chars: usize) -> String {
    if s.len() > max_chars {
        if let Some((end, _)) = s.char_indices().nth(max_chars) {
            let mut head = String::with_capacity(end + 3);
            head.push_str(&s[..end]);
            head.push_str("...");
            return head;
        }
    }
    s.to_owned()
}

fn safe_fts_tokens(tokenizer: &Tokenizer, raw: &str) -> String {
    Redactor::redact_owned(tokenizer.tokenize_for_fts(raw))
}

pub fn chunk_text_slices(
    s: &str,
    chunk_chars: usize,
    overlap_chars: usize,
) -> Vec<(usize, usize, &str)> {
    if s.trim().is_empty() || chunk_chars == 0 {
        return Vec::new();
    }
    let char_bytes: Vec<usize> = s
        .char_indices()
        .map(|(b, _)| b)
        .chain(std::iter::once(s.len()))
        .collect();
    let n_chars = char_bytes.len().saturating_sub(1);
    if n_chars == 0 {
        return Vec::new();
    }
    let step = chunk_chars.saturating_sub(overlap_chars).max(1);
    let mut out = Vec::new();
    let mut start = 0usize;
    loop {
        let end = start.saturating_add(chunk_chars).min(n_chars);
        let slice = &s[char_bytes[start]..char_bytes[end]];
        if !slice.trim().is_empty() {
            out.push((start, end, slice));
        }
        if end >= n_chars {
            break;
        }
        start += step;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_refuses_an_unversioned_database_before_modifying_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("archive.db");
        let db = Connection::open(&path)?;
        db.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);")?;
        drop(db);
        let before = std::fs::read(&path)?;
        assert!(Database::open_at_path(&path).is_err());
        assert_eq!(std::fs::read(path)?, before);
        Ok(())
    }

    #[test]
    fn immutable_read_requires_the_lock_and_no_journals() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let path = root.join("_system/engram.db");
        let without_lock = crate::builder::KbReadLock::acquire(root)?;
        assert!(!without_lock.is_held());
        Database::open(root)?.checkpoint_and_close()?;
        assert!(Database::quiet_reader(&path, &without_lock)?.is_none());
        let lock = crate::builder::KbReadLock::acquire(root)?;
        assert!(Database::quiet_reader(&path, &lock)?.is_some());
        for suffix in ["db-wal", "db-shm", "db-journal"] {
            let sidecar = path.with_extension(suffix);
            std::fs::write(&sidecar, [])?;
            assert!(Database::quiet_reader(&path, &lock)?.is_none());
            std::fs::remove_file(sidecar)?;
        }
        let writer = Database::open(root)?;
        writer.set_meta("test_commit", "visible")?;
        let (reader, immutable) = Database::locked_reader(root, &lock)?;
        assert!(!immutable);
        assert_eq!(reader.get_meta("test_commit")?.as_deref(), Some("visible"));
        Ok(())
    }

    #[test]
    fn view_batches_keep_sql_order_and_report_the_first_bad_field() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(dir.path())?;
        db.conn.execute_batch(
            r#"WITH RECURSIVE seq(n) AS (
                   VALUES (1) UNION ALL SELECT n+1 FROM seq WHERE n<640
               )
               INSERT INTO sessions
               SELECT 641-n, printf('case-%04d', n), 'id', 'a', 'title', 'user', '/work',
                      0, 1.25, 3, 4, 1, 'file', 'raw.md', json_array('问'||n),
                      '["one\nline","\ud83d\ude00"]', '[]', '[]', '[]', '[]', '[]', 'key'
               FROM seq;"#,
        )?;
        db.conn.execute(
            "UPDATE sessions SET asst_tail_json=?1 WHERE canonical_id='case-0300'",
            [serde_json::to_string(&["文".repeat(180_000)])?],
        )?;
        let mut full = db.load_all_sessions()?;
        assert_eq!(full.len(), 640);
        assert_eq!(full[256].canonical_id, "case-0257");
        for row in &mut full {
            row.asst_tail.clear();
        }
        assert_eq!(db.view_sessions()?, full);
        // A conversion error in the next batch or later in the same row
        // must not mask an earlier JSON error.
        db.conn.execute_batch(
            "UPDATE sessions SET prompts_json='[false]' WHERE canonical_id='case-0256';
             UPDATE sessions SET agent=x'ff' WHERE canonical_id='case-0257';",
        )?;
        let expected = db.load_all_sessions().unwrap_err().to_string();
        assert_eq!(db.view_sessions().unwrap_err().to_string(), expected);
        db.conn.execute(
            "UPDATE sessions SET content_hash=x'ff' WHERE canonical_id='case-0256'",
            [],
        )?;
        assert_eq!(db.view_sessions().unwrap_err().to_string(), expected);
        Ok(())
    }
}
