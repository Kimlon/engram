//! Optional negative filter for the substring scan. Each bit represents a
//! four-byte sequence somewhere in a block of 64 winning sessions. A missing
//! bit proves absence. A set bit never produces a hit: the normal scoped,
//! column-by-column matcher must still confirm it.
//!
//! Build from the exact persisted bytes (including JSON escaping). An older
//! writer, a source-only edit or a winner change invalidates affected blocks
//! in the same SQLite transaction. Missing blocks, an older database, damaged
//! entries and unsupported short terms all fall back to the original scan.
use crate::db::Database;
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

// Fit a mask, its digest and SQLite record overhead into one 4 KiB page.
const BYTES: usize = 3968;
const QUEUE_BYTES: usize = 384 * 1024;
const SHIFT: u32 = 6;
const BLOCK: i64 = 1 << SHIFT;
const MAX_KEY: i64 = i64::MAX / BLOCK;
// Outside the range of any shifted rowid. Sorting it first lets a negative
// lookup on a large archive finish after reading just one SQLite page.
const ALL: i64 = i64::MIN;

fn positions(input: &[u8]) -> impl Iterator<Item = usize> + '_ {
    // Slide the little-endian four-byte window one byte at a time. Share
    // exactly the same ASCII fold between indexing and query evaluation.
    let mut word = 0_u32;
    input
        .iter()
        .map(move |c| {
            word = (word >> 8) | (u32::from(c.to_ascii_lowercase()) << 24);
            let h = word.wrapping_mul(0x9e37_79b1);
            ((u64::from(h) * (BYTES * 8) as u64) >> 32) as usize
        })
        .skip(3)
}

fn digest(key: i64, mask: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(key.to_le_bytes());
    hash.update(mask);
    hash.finalize().into()
}

// Keep the four-byte masks byte-compatible with old clients. The optional
// companion covers ASCII pairs, UTF-8 triples for a single character, and
// the characters surrounding literal spaces in decoded winning answers.
const PAIRS: usize = 128;
const SHORT: usize = 1024;
const EXTRA: usize = SHORT + PAIRS;

fn short_position(word: u32) -> usize {
    (word.wrapping_mul(0x9e37_79b1) >> 19) as usize
}

fn short_key(text: &str) -> Option<usize> {
    match text.as_bytes() {
        [a, b] if text.is_ascii() => {
            Some(short_position(
                u16::from_be_bytes([a.to_ascii_lowercase(), b.to_ascii_lowercase()]) as u32,
            ))
        }
        [a, b, c] if *a >= 0xe0 => Some(short_position(u32::from_be_bytes([0, *a, *b, *c]))),
        _ => None,
    }
}

fn pairs(text: &str) -> impl Iterator<Item = usize> + '_ {
    text.match_indices(' ').filter_map(move |(at, _)| {
        let a = text[..at].chars().next_back()?.to_lowercase().next_back()? as u32;
        let b = text[at + 1..].chars().next()?.to_lowercase().next()? as u32;
        let hash = a.wrapping_mul(0x9e37_79b1) ^ b.wrapping_mul(0xab1939fd);
        Some((hash >> 22) as usize)
    })
}

struct Edges([u8; EXTRA]);

impl Edges {
    fn new() -> Self {
        Self([0; EXTRA])
    }
    fn words(&mut self, bytes: &[u8]) {
        // A UTF-8 triple ends in two continuation bytes, so it cannot
        // displace any ASCII pair. Fold exactly as in the fallback scan.
        let mut word = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            word = ((word << 8) | u32::from(byte.to_ascii_lowercase())) & 0x00ff_ffff;
            if i == 0 {
                continue;
            }
            let is_triple = (0xe0..=0xef).contains(&(word >> 16)) && word & 0xc0c0 == 0x8080;
            let bit = short_position(if is_triple { word } else { word & 0xffff });
            self.0[PAIRS + bit / 8] |= 1 << (bit % 8);
        }
    }
    fn messages(&mut self, messages: &[String]) {
        for text in messages {
            for bit in pairs(text) {
                self.0[bit / 8] |= 1 << (bit % 8);
            }
        }
    }
    fn append(&mut self, row: &rusqlite::Row<'_>) {
        // Decode the same fields as visit_winners. Never let this
        // optimization hide a malformed winner or cross a turn boundary.
        match crate::db::row_to_source_record(row) {
            Ok(rec) => self.messages(&rec.asst),
            Err(_) => self.0[..PAIRS].fill(255),
        }
    }
    fn merge(&mut self, other: &[u8]) {
        for (a, b) in self.0.iter_mut().zip(other) {
            *a |= b;
        }
    }
    fn save(&self, stmt: &mut rusqlite::Statement<'_>, key: i64) -> rusqlite::Result<()> {
        let mut bytes = self.0.to_vec();
        bytes.extend_from_slice(&digest(key, &self.0));
        stmt.execute(params![key, bytes])?;
        Ok(())
    }
}

fn edges_ready(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT count(*)=3 FROM sqlite_schema WHERE
            (type='table' AND name='search_short_v1') OR
            (type='trigger' AND name='engram_short_d' AND tbl_name='substring_blocks_v1') OR
            (type='trigger' AND name='engram_short_u' AND tbl_name='source_records')",
        [],
        |r| r.get(0),
    )
}

fn checked_edges(key: i64, bits: &[u8]) -> Option<&[u8]> {
    if bits.len() != EXTRA + 32 || digest(key, &bits[..EXTRA]) != bits[EXTRA..] {
        None
    } else {
        Some(&bits[..EXTRA])
    }
}

fn proven(db: &Database, test: impl FnOnce(&[u8]) -> bool) -> Result<bool> {
    if !available(&db.conn)? || !edges_ready(&db.conn)? {
        return Ok(false);
    }
    let mut stmt = db.conn.prepare(
        "SELECT e.data FROM search_short_v1 e
         JOIN substring_blocks_v1 s ON e.block=s.block WHERE e.block=?1",
    )?;
    let mut rows = stmt.query([ALL])?;
    let Some(row) = rows.next()? else {
        return Ok(false);
    };
    Ok(checked_edges(ALL, row.get_ref(0)?.as_blob()?).is_some_and(test))
}

fn no_short(db: &Database, terms: &[&str]) -> Result<bool> {
    if !terms.iter().all(|s| short_key(s).is_some()) {
        return Ok(false);
    }
    proven(db, |bits| {
        terms
            .iter()
            .all(|s| short_key(s).is_some_and(|pos| bits[PAIRS + pos / 8] & (1 << (pos % 8)) == 0))
    })
}

pub(in crate::recall) fn no_answer_phrase(db: &Database, q: &str) -> Result<bool> {
    // Greek final sigma is context-sensitive. A chunk may have different
    // boundaries from the full message, so always verify such queries.
    if !q.contains(' ') || q.contains(['Σ', 'σ', 'ς']) {
        return Ok(false);
    }
    proven(db, |bits| {
        pairs(q).any(|pos| bits[pos / 8] & (1 << (pos % 8)) == 0)
    })
}

// SQLite owns each column until the cursor advances. Queue at most eight
// blocks, with a fixed byte budget per block. Large fields and small repairs
// can update the same mask directly without a copy or a worker.
struct Pending {
    edges: Edges,
    bits: [u8; BYTES],
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl Pending {
    fn include(bits: &mut [u8; BYTES], bytes: &[u8]) {
        for pos in positions(bytes) {
            bits[pos / 8] |= 1 << (pos % 8);
        }
    }

    fn add(&mut self, bytes: &[u8], parallel: bool) {
        if bytes.len() < 2 {
            return;
        }
        if parallel && bytes.len() <= QUEUE_BYTES - self.bytes.len() {
            self.bytes.extend_from_slice(bytes);
            self.ends.push(self.bytes.len());
        } else {
            Self::include(&mut self.bits, bytes);
            self.edges.words(bytes);
        }
    }

    fn finish(&mut self) {
        let mut start = 0;
        for end in self.ends.drain(..) {
            Self::include(&mut self.bits, &self.bytes[start..end]);
            self.edges.words(&self.bytes[start..end]);
            start = end;
        }
        self.bytes.clear();
    }
}

// Speculative masks for a new archive. Only accept these after the
// transaction has verified the winning sources, the absence of triggers
// and every actual document ID. Otherwise rebuild from the committed rows.
pub(crate) struct Prepared(Vec<Pending>);

pub(crate) fn prepare(
    rows: &[crate::db::SessionUpsertEntry],
    sources: &[crate::db::DirtyFileUpdate],
) -> Option<Prepared> {
    if !(1024..=250_000).contains(&rows.len()) {
        return None;
    }
    let mut winners = std::collections::HashMap::with_capacity(rows.len());
    for source in sources {
        for row in &source.rows {
            if winners.len() >= 250_000
                || winners
                    .insert((row.source_path.as_str(), row.canonical_id.as_str()), row)
                    .is_some()
            {
                return None;
            }
        }
    }
    // doc_id starts at one, so the first block holds only 63 records.
    let blocks = (0..=(rows.len() >> SHIFT))
        .into_par_iter()
        .map(|key| {
            let mut chunk = Pending {
                bits: [0; BYTES],
                edges: Edges::new(),
                bytes: Vec::new(),
                ends: Vec::new(),
            };
            let end = rows.len().min(((key + 1) << SHIFT) - 1);
            for (s, _, _) in &rows[(key << SHIFT).saturating_sub(1)..end] {
                let raw = winners.get(&(s.source_path.as_str(), s.canonical_id.as_str()))?;
                let (prompt, tail) = crate::db::session_samples(s);
                let mut add = |bytes: &[u8]| {
                    Pending::include(&mut chunk.bits, bytes);
                    chunk.edges.words(bytes);
                };
                add(s.title.as_bytes());
                add(&serde_json::to_vec(&prompt).ok()?);
                add(&serde_json::to_vec(&tail).ok()?);
                add(&serde_json::to_vec(&s.conclusions).ok()?);
                add(&serde_json::to_vec(&s.artifacts).ok()?);
                if raw.prompts != prompt {
                    add(&serde_json::to_vec(&raw.prompts).ok()?);
                }
                if raw.asst != tail {
                    add(&serde_json::to_vec(&raw.asst).ok()?);
                }
                chunk.edges.messages(&raw.asst);
            }
            Some(chunk)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Prepared(blocks))
}

fn available(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*)=7 FROM sqlite_master
         WHERE (type='table' AND name='substring_blocks_v1') OR
               (type='trigger' AND name IN ('engram_sub_si','engram_sub_su','engram_sub_sd',
                                            'engram_sub_ri','engram_sub_ru','engram_sub_rd'))",
        [],
        |r| r.get(0),
    )
}

fn install(conn: &Connection) -> rusqlite::Result<()> {
    // Never trust blocks that might have survived a missing trigger.
    conn.execute_batch("DELETE FROM substring_blocks_v1;")?;
    for (name, event, ids) in [
        ("si", "INSERT ON sessions", "NEW.doc_id >> 6"),
        ("sd", "DELETE ON sessions", "OLD.doc_id >> 6"),
        ("su", "UPDATE OF doc_id,rowid,_rowid_,oid,canonical_id,source_path,title,prompts_json,conclusions_json,artifacts_json,asst_tail_json ON sessions", "OLD.doc_id >> 6, NEW.doc_id >> 6"),
        ("ri", "INSERT ON source_records", "SELECT doc_id >> 6 FROM sessions WHERE canonical_id=NEW.canonical_id"),
        ("rd", "DELETE ON source_records", "SELECT doc_id >> 6 FROM sessions WHERE canonical_id=OLD.canonical_id"),
        ("ru", "UPDATE OF source_path,canonical_id,prompts_json,asst_json ON source_records", "SELECT doc_id >> 6 FROM sessions WHERE canonical_id IN (OLD.canonical_id, NEW.canonical_id)"),
    ] {
        conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS engram_sub_{name} AFTER {event}
             BEGIN DELETE FROM substring_blocks_v1 WHERE block={ALL} OR block IN ({ids}); END;"
        ))?;
    }
    Ok(())
}

/// On an explicit no-change build, upgrade an old archive once without
/// decoding all sessions. Reads and read-only archive checks never backfill.
pub(crate) fn backfill_substring_blocks(db: &Database, count: usize) -> Result<()> {
    if count < BLOCK as usize {
        return Ok(());
    }
    if available(&db.conn)? {
        let ready = if count >= 16 * BLOCK as usize {
            db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM substring_blocks_v1 WHERE block=?1)",
                [ALL],
                |r| r.get::<_, bool>(0),
            )?
        } else {
            db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM substring_blocks_v1)",
                [],
                |r| r.get::<_, bool>(0),
            )?
        };
        if ready {
            return Ok(());
        }
    }
    refresh_substring_blocks(db, count)
}

pub(crate) fn refresh_substring_blocks(db: &Database, count: usize) -> Result<()> {
    refresh(db, count, None)
}
pub(crate) fn refresh(db: &Database, count: usize, prepared: Option<Prepared>) -> Result<()> {
    if count < BLOCK as usize {
        return Ok(());
    }
    let tx = db.conn.unchecked_transaction()?;
    // Older writers invalidate the four-byte masks on source changes.
    // Remove the matching companion even for such writes. Other metadata
    // edits (e.g. a damaged timeline) also disable quotation pruning.
    if !edges_ready(&tx)? {
        tx.execute_batch(&format!("CREATE TABLE IF NOT EXISTS search_short_v1(block INTEGER PRIMARY KEY, data BLOB NOT NULL);
       DELETE FROM search_short_v1;
       CREATE TRIGGER IF NOT EXISTS engram_short_d AFTER DELETE ON substring_blocks_v1
       BEGIN DELETE FROM search_short_v1 WHERE block=OLD.block; END;
       CREATE TRIGGER IF NOT EXISTS engram_short_u AFTER UPDATE ON source_records
       BEGIN DELETE FROM search_short_v1 WHERE block={ALL} OR block IN (
           SELECT doc_id >> 6 FROM sessions WHERE canonical_id IN (OLD.canonical_id,NEW.canonical_id)
       ); END;"))?;
    }
    if !available(&tx)? {
        install(&tx)?;
    }
    {
        // Derive completeness from this same transaction, including sparse
        // and negative rowids. Never fold an unchecked mask into the union.
        let mut pending = tx
            .prepare("SELECT DISTINCT doc_id >> 6 FROM sessions")?
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<BTreeSet<_>>>()?;
        let mut union = (pending.len() >= 16).then_some([0_u8; BYTES]);
        let mut merge = |bits: &[u8]| {
            if let Some(all) = &mut union {
                for (a, b) in all.iter_mut().zip(bits) {
                    *a |= b;
                }
            }
        };
        // A valid legacy block may have no short-term data. Such a
        // block cannot prove a miss in the union.
        let mut all_edges = Edges::new();
        let mut existing = tx.prepare("SELECT s.block,s.bits,s.checksum,e.data FROM substring_blocks_v1 s LEFT JOIN search_short_v1 e ON s.block=e.block")?;
        let mut old = existing.query([])?;
        while let Some(row) = old.next()? {
            let key = row.get::<_, i64>(0)?;
            if !pending.contains(&key) {
                continue;
            }
            if let (Ok(bits), Ok(checksum)) = (row.get_ref(1)?.as_blob(), row.get_ref(2)?.as_blob())
            {
                if bits.len() == BYTES && digest(key, bits) == checksum {
                    pending.remove(&key);
                    merge(bits);
                    if let Some(v) = row
                        .get_ref(3)?
                        .as_blob()
                        .ok()
                        .and_then(|v| checked_edges(key, v))
                    {
                        all_edges.merge(v);
                    } else {
                        all_edges.0.fill(255);
                    }
                }
            }
        }
        let mut read = tx.prepare(
            "SELECT sr.source_path,sr.canonical_id,sr.native_id,sr.agent,sr.source_priority,sr.msgs,sr.raw_chars,
                    sr.title,sr.title_src,sr.cwd,sr.start_ts,sr.end_ts,sr.prompts_json,sr.asst_json,
                    sr.timeline_json,sr.truncated_messages,sr.unsupported_messages,
                    s.prompts_json,s.title,s.conclusions_json,s.artifacts_json,s.asst_tail_json FROM sessions s
             LEFT JOIN source_records sr ON sr.source_path=s.source_path AND sr.canonical_id=s.canonical_id
             WHERE s.doc_id BETWEEN ?1 AND ?2"
        )?;

        let mut save = tx.prepare("INSERT OR REPLACE INTO substring_blocks_v1 VALUES(?1,?2,?3)")?;
        let mut extra = tx.prepare("INSERT OR REPLACE INTO search_short_v1 VALUES(?1,?2)")?;
        let keys: Vec<_> = pending.into_iter().collect();
        let fast = prepared
            .filter(|p| p.0.len() == keys.len() && keys.iter().copied().eq(0..keys.len() as i64));
        let mut batch: Vec<_> = (0..keys.len().min(8))
            .map(|_| Pending {
                edges: Edges::new(),
                bits: [0; BYTES],
                bytes: if fast.is_none() && keys.len() > 1 {
                    Vec::with_capacity(QUEUE_BYTES)
                } else {
                    Vec::new()
                },
                ends: Vec::new(),
            })
            .collect();
        for group in keys.chunks(8) {
            let parallel = fast.is_none() && group.len() > 1 && rayon::current_num_threads() > 1;
            for (&key, block) in group.iter().zip(&mut batch) {
                if let Some(ready) = &fast {
                    let now = &ready.0[key as usize];
                    block.bits = now.bits;
                    block.edges.0 = now.edges.0;
                    continue;
                }
                block.bits.fill(0);
                block.edges = Edges::new();
                let start = key << SHIFT;
                let mut rows = read.query([start, start | (BLOCK - 1)])?;
                while let Some(row) = rows.next()? {
                    if !matches!(row.get_ref(0)?, rusqlite::types::ValueRef::Null) {
                        block.edges.append(row);
                    }
                    for col in [17, 18, 19, 20, 21, 12, 13] {
                        if let Some(value) = row.get_ref(col)?.as_bytes_or_null()? {
                            // The stored sample often covers the entire transcript.
                            let sample: Option<usize> = match col {
                                12 => Some(17),
                                13 => Some(21),
                                _ => None,
                            };
                            if let Some(i) = sample {
                                if row.get_ref(i)?.as_bytes_or_null()? == Some(value) {
                                    continue;
                                }
                            }
                            block.add(value, parallel);
                        }
                    }
                }
            }
            if parallel {
                batch[..group.len()]
                    .par_iter_mut()
                    .for_each(Pending::finish);
            }
            for (&key, block) in group.iter().zip(&batch) {
                let bits = &block.bits;
                merge(bits);
                save.execute(params![key, bits.as_slice(), digest(key, bits).as_slice()])?;
                all_edges.merge(&block.edges.0);
                block.edges.save(&mut extra, key)?;
            }
        }
        if let Some(bits) = union {
            save.execute(params![ALL, bits.as_slice(), digest(ALL, &bits).as_slice()])?;
            all_edges.save(&mut extra, ALL)?;
        }
    }
    tx.commit()?;
    Ok(())
}

// Return the complement of all *proven* misses. Even a sparse or partially
// rebuilt index includes all unindexed document IDs in the resulting scan.
pub(super) fn ranges(db: &Database, terms: &[&str]) -> Result<Vec<(i64, i64)>> {
    if terms.iter().all(|s| s.len() <= 3) && no_short(db, terms).unwrap_or(false) {
        return Ok(Vec::new());
    }
    if terms.iter().any(|t| t.len() < 4) || !available(&db.conn)? {
        return Ok(vec![(i64::MIN, i64::MAX)]);
    }
    let needles: Vec<Vec<_>> = terms
        .iter()
        .map(|term| positions(term.as_bytes()).take(32).collect())
        .collect();
    let mut query = db
        .conn
        .prepare("SELECT block,bits,checksum FROM substring_blocks_v1 ORDER BY block")?;
    let mut rows = query.query([])?;
    let mut start = i64::MIN;
    let mut spans = Vec::new();
    while let Some(row) = rows.next()? {
        let Ok(key) = row.get::<_, i64>(0) else {
            continue;
        };
        if key != ALL && !(0..MAX_KEY).contains(&key) {
            continue;
        }
        let (Ok(bits), Ok(checksum)) = (row.get_ref(1)?.as_blob(), row.get_ref(2)?.as_blob())
        else {
            continue;
        };
        if bits.len() != BYTES
            || needles
                .iter()
                .any(|positions| positions.iter().all(|&p| bits[p / 8] & (1 << (p % 8)) != 0))
            || digest(key, bits) != checksum
        {
            continue;
        }
        if key == ALL {
            return Ok(Vec::new());
        }
        let low = key << SHIFT;
        if start < low {
            spans.push((start, low - 1));
        }
        start = low + BLOCK;
    }
    spans.push((start, i64::MAX));
    Ok(spans)
}

#[cfg(test)]
mod tests {
    use super::super::{run_substring_fallback_candidates, Scan, SearchFilters};
    use super::*;

    fn archive() -> Result<(tempfile::TempDir, Database)> {
        let dir = tempfile::tempdir()?;
        let db = Database::open_at_path(&dir.path().join("test.db"))?;
        db.conn.execute_batch(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<193)
             INSERT INTO sessions SELECT n,'sid'||n,'id'||n,'codex','Title','user','/demo',0,0,
               0,0,0,'file'||n,'raw.md','[]','[]','[]','[]','[]','[]','[]','hash' FROM ids;
             UPDATE sessions SET prompts_json='[\"蓝色星河\"]' WHERE doc_id=63;
             UPDATE sessions SET artifacts_json='[{\"kind\":\"log\",\"value\":\"AbCdEf\"}]' WHERE doc_id=64;
             INSERT INTO source_records VALUES('file128','sid128','id','codex',0,0,0,'','','',0,0,
               '[]','[\"Line\\nCase\\\\Path\"]','[]',0,0);
             INSERT INTO source_records VALUES('other','sid128','id','codex',0,0,0,'','','',0,0,
               '[]','[\"discarded\"]','[]',0,0);"
        )?;
        Ok((dir, db))
    }

    fn find(db: &Database, text: &str, mode: Scan) -> Result<Vec<i64>> {
        let filters = SearchFilters {
            range: Default::default(),
            agent: None,
            scope: None,
            tag: None,
        };
        let mut ids = run_substring_fallback_candidates(db, text, &[], &filters, mode)?;
        ids.sort_unstable();
        Ok(ids)
    }

    #[test]
    fn rolling_positions_preserve_the_four_byte_encoding() {
        let all = (0u8..=255).cycle().take(512).collect::<Vec<_>>();
        for bytes in [
            &all[..],
            b"",
            b"A",
            b"Ab",
            b"ABC",
            b"ABcD",
            "中文Abc𠀀".as_bytes(),
        ] {
            let expected = bytes.windows(4).map(|w| {
                let folded =
                    u32::from_le_bytes([w[0], w[1], w[2], w[3]].map(|b| b.to_ascii_lowercase()));
                ((u64::from(folded.wrapping_mul(0x9e37_79b1)) * (BYTES * 8) as u64) >> 32) as usize
            });
            assert!(positions(bytes).eq(expected));
        }
    }

    #[test]
    fn queued_and_streamed_columns_produce_identical_masks() -> Result<()> {
        let (_dir, mut db) = archive()?;
        db.conn.execute_batch(
            "WITH RECURSIVE ids(n) AS (VALUES(194) UNION ALL SELECT n+1 FROM ids WHERE n<1050)
             INSERT INTO sessions SELECT n,'sid'||n,'id'||n,'codex','Title'||n,'user','/demo',0,0,
               0,0,0,'file'||n,'raw.md','[]','[]','[]','[]','[]','[]','[]','hash' FROM ids;
             INSERT INTO source_records
               SELECT source_path,canonical_id,id,agent,0,0,0,'','','',0,0,
                 prompts_json,asst_tail_json,'[]',0,0 FROM sessions WHERE doc_id>193;",
        )?;
        let long = format!(r#"["{}仅在尾部"]"#, "Abcd".repeat(QUEUE_BYTES / 4));
        db.conn.execute(
            "UPDATE source_records SET asst_json=?1 WHERE source_path='file200'",
            [long],
        )?;
        let mut expected = std::collections::BTreeMap::new();
        let mut q = db.conn.prepare(
            "SELECT s.doc_id,s.prompts_json,s.title,s.conclusions_json,s.artifacts_json,
               s.asst_tail_json,sr.prompts_json,sr.asst_json FROM sessions s LEFT JOIN source_records sr
               ON sr.source_path=s.source_path AND sr.canonical_id=s.canonical_id",
        )?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let key = r.get::<_, i64>(0)? >> SHIFT;
            let bits = expected.entry(key).or_insert([0u8; BYTES]);
            for col in 1..=7 {
                if let Some(bytes) = r.get_ref(col)?.as_bytes_or_null()? {
                    for p in positions(bytes) {
                        bits[p / 8] |= 1 << (p % 8);
                    }
                }
            }
        }
        drop(rows);
        drop(q);
        let mut union = [0u8; BYTES];
        for bits in expected.values() {
            for (a, b) in union.iter_mut().zip(bits) {
                *a |= b;
            }
        }
        expected.insert(ALL, union);
        for threads in [1, 3] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()?;
            let reader = &mut db;
            pool.install(move || refresh_substring_blocks(reader, 1050))?;
            for (&key, bits) in &expected {
                let actual = db.conn.query_row(
                    "SELECT bits FROM substring_blocks_v1 WHERE block=?1",
                    [key],
                    |r| r.get::<_, Vec<u8>>(0),
                )?;
                assert_eq!(actual, bits.as_slice(), "block {key}");
            }
            assert_eq!(find(&db, "仅在尾部", Scan::WithSource)?, [200]);
            db.conn.execute("DELETE FROM substring_blocks_v1", [])?;
        }
        Ok(())
    }

    #[test]
    fn matches_unindexed_scan_including_json_and_winner_boundaries() -> Result<()> {
        let (_dir, db) = archive()?;
        let cases = [
            "蓝色",
            "abcdef",
            "ab",
            "ine\\ncASe",
            "case\\\\path",
            "missing abcdef 蓝色",
            "discarded",
            "unrelated",
        ];
        let check = || -> Result<Vec<_>> {
            cases
                .iter()
                .flat_map(|q| {
                    [Scan::Prompts, Scan::Summary, Scan::WithSource]
                        .into_iter()
                        .map(|mode| find(&db, q, mode))
                })
                .collect()
        };
        let old = check()?;
        assert_eq!(find(&db, "蓝色", Scan::Prompts)?, [63]);
        assert_eq!(find(&db, "abcdef", Scan::Summary)?, [64]);
        assert_eq!(find(&db, "ine\\ncase", Scan::WithSource)?, [128]);
        assert!(find(&db, "discarded", Scan::WithSource)?.is_empty());
        assert!(!available(&db.conn)?);
        backfill_substring_blocks(&db, db.count_sessions()?)?;
        assert!(available(&db.conn)?);
        let changes = db.conn.total_changes();
        backfill_substring_blocks(&db, db.count_sessions()?)?;
        assert_eq!(db.conn.total_changes(), changes);
        assert_eq!(check()?, old);
        assert_eq!(
            ranges(&db, &["unrelated"])?,
            [(i64::MIN, -1), (256, i64::MAX)]
        );
        assert_eq!(ranges(&db, &["ab", "missing"])?, [(i64::MIN, i64::MAX)]);
        // A damaged mask, an absent block and an uninstalled trigger must
        // not be interpreted as a proof of absence.
        db.conn.execute_batch(
            "UPDATE substring_blocks_v1 SET bits=zeroblob(3968) WHERE block=0;
             DELETE FROM substring_blocks_v1 WHERE block=1;",
        )?;
        assert_eq!(check()?, old);
        db.conn.execute_batch("DROP TRIGGER engram_sub_ru;")?;
        assert_eq!(check()?, old);
        assert_eq!(ranges(&db, &["unrelated"])?, [(i64::MIN, i64::MAX)]);
        Ok(())
    }

    #[test]
    fn archive_mask_is_checked_and_invalidated_with_each_writer() -> Result<()> {
        let (_dir, db) = archive()?;
        db.conn.execute_batch(
            "WITH RECURSIVE ids(n) AS (VALUES(4) UNION ALL SELECT n+1 FROM ids WHERE n<16)
             INSERT INTO sessions SELECT n*64,'sid'||(n*64),'id'||(n*64),'codex','Title','user','/demo',0,0,
               0,0,0,'file'||(n*64),'raw.md','[]','[]','[]','[]','[]','[]','[]','hash' FROM ids;"
        )?;
        let refresh = || refresh_substring_blocks(&db, db.count_sessions()?);
        refresh()?;
        assert!(ranges(&db, &["unrelated"])?.is_empty());
        assert_eq!(find(&db, "unrelated abcdef", Scan::Summary)?, [64]);
        db.conn.execute(
            "UPDATE substring_blocks_v1 SET bits=zeroblob(3968) WHERE block=?1",
            [ALL],
        )?;
        assert_eq!(find(&db, "abcdef", Scan::Summary)?, [64]);
        db.conn
            .execute_batch("UPDATE substring_blocks_v1 SET bits=zeroblob(3968) WHERE block=1")?;
        refresh()?;
        assert!(ranges(&db, &["unrelated"])?.is_empty());
        assert_eq!(find(&db, "abcdef", Scan::Summary)?, [64]);
        db.conn
            .execute_batch("UPDATE sessions SET rowid=260 WHERE doc_id=64")?;
        assert_eq!(find(&db, "abcdef", Scan::Summary)?, [260]);
        assert!(!ranges(&db, &["unrelated"])?.is_empty());
        refresh()?;
        db.conn.execute_batch(
            "UPDATE source_records SET asst_json='[\"unrelated\"]' WHERE source_path='file128'",
        )?;
        assert_eq!(find(&db, "unrelated", Scan::WithSource)?, [128]);
        refresh()?;
        assert_eq!(find(&db, "unrelated", Scan::WithSource)?, [128]);
        // A read after the optional table is dropped must still find results.
        db.conn.execute_batch("DROP TABLE substring_blocks_v1")?;
        assert_eq!(find(&db, "unrelated", Scan::WithSource)?, [128]);
        let reopened = Database::open_at_path(&db.path)?;
        reopened
            .conn
            .execute_batch("UPDATE sessions SET title='new-title' WHERE doc_id=2")?;
        assert_eq!(find(&reopened, "new-title", Scan::Summary)?, [2]);
        Ok(())
    }

    #[test]
    fn old_writers_and_winner_changes_invalidate_only_affected_blocks() -> Result<()> {
        let (_dir, db) = archive()?;
        let refresh = || refresh_substring_blocks(&db, db.count_sessions()?);
        refresh()?;
        db.conn.execute_batch(
            "UPDATE source_records SET asst_json='[\"newEvidence\"]' WHERE source_path='file128';
             UPDATE sessions SET title='outside' WHERE doc_id=65;",
        )?;
        assert_eq!(
            ranges(&db, &["unrelated"])?,
            [(i64::MIN, -1), (64, 191), (256, i64::MAX)]
        );
        assert_eq!(find(&db, "newevidence", Scan::WithSource)?, [128]);
        assert_eq!(find(&db, "outside", Scan::Summary)?, [65]);
        refresh()?;
        db.conn
            .execute_batch("UPDATE sessions SET source_path='other' WHERE doc_id=128;")?;
        assert_eq!(find(&db, "discarded", Scan::WithSource)?, [128]);
        assert!(find(&db, "newevidence", Scan::WithSource)?.is_empty());
        refresh()?;
        db.conn.execute_batch("DELETE FROM source_records WHERE source_path='other'; DELETE FROM sessions WHERE doc_id=65;")?;
        assert!(find(&db, "discarded outside", Scan::WithSource)?.is_empty());
        assert_eq!(
            ranges(&db, &["unrelated"])?,
            [(i64::MIN, -1), (64, 191), (256, i64::MAX)]
        );
        Ok(())
    }

    #[test]
    fn short_filters_must_cover_all_serialized_windows() {
        let mut mask = Edges::new();
        let ascii: Vec<u8> = (0u8..128).collect();
        let raw = [
            b"V2".as_slice(),
            "双🌉ZK /Σ I café".as_bytes(),
            &ascii,
            &[0xe0, b'Q', b'8', 0xff, b'B', b'C'],
        ];
        for s in raw {
            mask.words(s);
            for w in s.windows(2).chain(s.windows(3)) {
                if let Ok(text) = std::str::from_utf8(w) {
                    if let Some(pos) = short_key(&text.to_ascii_lowercase()) {
                        assert_ne!(mask.0[PAIRS + pos / 8] & (1 << (pos % 8)), 0, "{text:?}");
                    }
                }
            }
        }
        for s in ["z", "Åb", "𠀀", "é"] {
            assert!(short_key(s).is_none());
        }
    }

    #[test]
    fn short_filters_keep_escaped_sources_clipped_quotes_and_legacy_writes() -> Result<()> {
        let (_dir, db) = archive()?;
        db.conn.execute_batch(r#"
            WITH RECURSIVE ids(n) AS (VALUES(4) UNION ALL SELECT n+1 FROM ids WHERE n<16)
            INSERT INTO sessions SELECT n*64,'sid'||(n*64),'id'||(n*64),'codex','Title','user','/demo',0,0,
               0,0,0,'file'||(n*64),'raw.md','[]','[]','[]','[]','[]','[]','[]','hash' FROM ids;
            UPDATE source_records SET asst_json='["Trace \u004b","İ 位","👋 A","ΟΣ A","B  C"]' WHERE source_path='file128';
            UPDATE sessions SET title='V2' WHERE doc_id=15;
            UPDATE source_records SET prompts_json='["锚"]' WHERE source_path='file128';
        "#)?;
        let refresh = || refresh_substring_blocks(&db, db.count_sessions()?);
        let absent = |q: &str| no_answer_phrase(&db, q);
        let full = |q: &str| find(&db, q, Scan::WithSource);
        assert!(!absent("w1 y3").unwrap_or(false));
        refresh()?;
        for q in [
            "trace k",
            "e k",
            "i\u{307} 位",
            "👋 a",
            "ος a",
            "οσ a",
            "b  c",
        ] {
            assert!(!absent(q)?, "{q}");
        }
        assert!(absent("w1 y3")?);
        assert_eq!(full("v2")?, [15]);
        assert_eq!(full("锚")?, [128]);
        assert!(ranges(&db, &["zz", "辆"])?.is_empty());
        assert_eq!(full("zz 锚")?, [128]);
        db.conn.execute_batch(r#"SAVEPOINT u;UPDATE source_records SET asst_json='["W1 Y3","ZZ"]' WHERE source_path='file128';"#)?;
        assert!(!absent("w1 y3")?);
        assert_eq!(full("zz")?, [128]);
        db.conn.execute_batch("ROLLBACK TO u; RELEASE u;")?;
        assert!(absent("w1 y3")?);
        db.conn.execute_batch(
            "UPDATE source_records SET timeline_json='{' WHERE source_path='file128';",
        )?;
        assert!(!absent("w1 y3")?);
        refresh()?;
        assert!(!absent("w1 y3")?);
        db.conn.execute_batch("UPDATE source_records SET timeline_json='[]', asst_json='[]' WHERE source_path='file128';")?;
        refresh()?;
        assert!(absent("w1 y3")?);
        db.conn.execute(
            "UPDATE search_short_v1 SET data=zeroblob(length(data)) WHERE block=?1",
            [ALL],
        )?;
        assert!(!absent("w1 y3")?);
        assert_eq!(full("v2")?, [15]);
        refresh()?;
        assert!(absent("w1 y3")?);
        db.conn.execute_batch("DROP TRIGGER engram_short_d;")?;
        assert!(!absent("w1 y3")?);
        assert_eq!(full("v2")?, [15]);
        Ok(())
    }
}
