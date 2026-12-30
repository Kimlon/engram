use crate::bindings::Bindings;
use crate::builder::{
    format_ymdhms, has_changes_in_sources, now_str, run_build, BuildOptions, KbReadLock,
};
use crate::config::Config;
use crate::db::{clip_str, Database, SourceRecordRow, StoredSession};
use crate::extract::{budget_prefix, est_tokens};
use crate::model::{GateState, Phase, Role, SearchHit, TopicPageMeta};
use crate::redact::Redactor;
use crate::tokenizer::{is_cjk, question_filler, QueryConcept, Tokenizer};
use anyhow::{bail, Result};
use chrono::{Local, NaiveDate, TimeZone, Utc};
use rusqlite::types::Value as SqlValue;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

mod artifacts;
mod memories;
pub use memories::{
    suggest, suggest_in, RuleReview, Suggestion, SuggestionEvidence, SuggestionLevel,
};
mod question;
mod quote;
mod rank;
pub(crate) use rank::{project_new_archive, projection_audit_text, refresh_search_projection};
mod snippet;
mod substring;
mod unified;
pub use unified::{search_preview, Answer, Intent, Request};
mod workspace;
pub(crate) use substring::blocks::{
    prepare as prepare_substrings, refresh as refresh_substring_blocks,
};

use substring::{run_substring_fallback_candidates, Scan};
use workspace::Workspace;
pub use workspace::{with_worktree_snapshot, workspace_matches};

// Build the optional ranking data at the same archive size on a fresh
// import, on growth, and on a clean rebuild of an older database.
pub(crate) const MIN_PROJECTION_SESSIONS: usize = 64;

pub(crate) fn backfill_search_indexes(db: &Database, count: usize) -> Result<()> {
    substring::backfill_substring_blocks(db, count)?;
    rank::backfill_search_projection(db, count)
}

/// Evaluate expected session identities with the same scope as search.
pub fn history_matcher(cfg: &Config, filter: &str) -> impl Fn(&str) -> bool {
    let workspace = Workspace::history(cfg, filter);
    move |cwd| workspace.matches(cwd)
}

pub(crate) fn scope_key(cfg: &Config, scope: &str) -> String {
    match Workspace::history(cfg, scope) {
        Workspace::All => "all".into(),
        Workspace::Segment(name) => serde_json::json!(["segment", name]).to_string(),
        Workspace::Single { roots, excluded } => match roots.as_slice() {
            [root] => serde_json::json!(["single", root, excluded]).to_string(),
            _ => serde_json::json!(["single", roots, excluded]).to_string(),
        },
        Workspace::Roots(mut roots) => {
            roots.sort_unstable();
            roots.dedup();
            serde_json::json!(["roots", roots]).to_string()
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub query: String,
    pub role: Option<Role>,
    pub since: Option<String>,
    pub agent: Option<String>,
    pub cwd: Option<String>,
    pub tag: Option<String>,
    pub limit: usize,
    pub offset: usize,
    pub use_synonyms: bool,
    pub force_gate: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            role: None,
            since: None,
            agent: None,
            cwd: None,
            tag: None,
            limit: 6,
            offset: 0,
            use_synonyms: true,
            force_gate: false,
        }
    }
}

#[derive(Debug)]
pub enum GateCheck {
    Allowed,
    Dormant(String),
    Uninitialized(String),
    Corrupt(String),
}

pub fn check_gate(kb_root: &Path, force_gate: bool) -> GateCheck {
    match gate_for_snapshot(kb_root, force_gate) {
        Ok((gate, _lock)) => gate,
        Err(e) => GateCheck::Corrupt(e.to_string()),
    }
}

/// Check and pin the published snapshot without discovering or indexing new sources.
pub fn gate_for_snapshot(kb_root: &Path, force_gate: bool) -> Result<(GateCheck, KbReadLock)> {
    let lock = KbReadLock::acquire(kb_root)?;
    Ok((check_gate_locked(kb_root, force_gate, Some(&lock)), lock))
}

fn check_gate_locked(kb_root: &Path, force_gate: bool, reader: Option<&KbReadLock>) -> GateCheck {
    let db_path = kb_root.join("_system").join("engram.db");
    let gate_path = kb_root.join("_system").join("gate.json");
    let text = match fs::read_to_string(&gate_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if !db_path.is_file() {
                return GateCheck::Uninitialized(
                    "知识库尚未构建（缺少 _system/engram.db 与 _system/gate.json），请先执行 engram build。".to_string(),
                );
            }
            return GateCheck::Corrupt(
                "门禁文件 _system/gate.json 缺失，请先执行 engram build 修复。".to_string(),
            );
        }
        Err(e) => {
            return GateCheck::Corrupt(format!("读取门禁文件 _system/gate.json 失败: {e}"));
        }
    };
    let gate = match serde_json::from_str::<GateState>(&text) {
        Ok(g) => g,
        Err(e) => {
            return GateCheck::Corrupt(format!("门禁文件 _system/gate.json 损坏: {e}"));
        }
    };
    if !db_path.is_file() {
        return GateCheck::Corrupt("主数据库缺失，请先执行 engram build 修复。".into());
    }
    let database = match reader {
        Some(lock) => Database::open_snapshot(kb_root, lock),
        None => Database::open_readonly(kb_root), // Caller holds the exclusive writer lock.
    };
    if let Err(e) = database.and_then(|db| db.ensure_consistent_for_read(kb_root)) {
        return GateCheck::Corrupt(e.to_string());
    }
    if gate.status == "dormant" && !force_gate {
        return GateCheck::Dormant(gate.reason);
    }
    GateCheck::Allowed
}

/// Keep the gate decision and the actual read on the same published archive.
/// Release the shared lock before requesting a build, then check the new gate.
pub fn gate_for_read(
    cfg: &Config,
    kb_root: &Path,
    force_gate: bool,
    refresh_count: &mut usize,
) -> Result<(GateCheck, KbReadLock)> {
    let (initial, lock) = gate_for_snapshot(kb_root, force_gate)?;
    if !matches!(initial, GateCheck::Dormant(_)) || *refresh_count != 0 {
        return Ok((initial, lock));
    }
    let discovery = cfg.discover_sources();
    if !has_changes_in_sources(cfg, kb_root, &discovery.sources)? {
        return Ok((initial, lock));
    }
    drop(lock);
    *refresh_count += 1;
    let summary = run_build(
        cfg,
        kb_root,
        &BuildOptions {
            quiet: true,
            ..Default::default()
        },
    )?;
    if summary.files_failed > 0 {
        bail!(
            "自动刷新有 {} 个文件未能处理，请执行 engram build 检查来源。",
            summary.files_failed
        );
    }
    gate_for_snapshot(kb_root, force_gate)
}

pub fn check_gate_with_auto_wake(
    cfg: &Config,
    kb_root: &Path,
    force_gate: bool,
) -> (GateCheck, bool) {
    let mut count = 0;
    match gate_for_read(cfg, kb_root, force_gate, &mut count) {
        Ok((check, _lock)) => (check, count > 0),
        Err(e) => (GateCheck::Corrupt(e.to_string()), false),
    }
}

pub fn load_gate(kb_root: &Path) -> Option<GateState> {
    let text = fs::read_to_string(kb_root.join("_system").join("gate.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// Strictly parse `--since` specification (`30d`, `2w`, `6m`, `1y`, `12h`, or `YYYY-MM-DD`).
/// Dates are interpreted at local midnight (falling back to UTC if ambiguous/invalid).
pub fn parse_since_strict(spec: Option<&str>) -> Result<Option<f64>> {
    let Some(raw) = spec else {
        return Ok(None);
    };
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Ok(None);
    }
    let now = Utc::now().timestamp() as f64;
    if let Some(unit) = s.chars().last() {
        let num_part = &s[..s.len() - unit.len_utf8()];
        if let Ok(num) = num_part.parse::<f64>() {
            if num.is_finite() && num >= 0.0 {
                let secs = match unit {
                    'h' => Some(num * 3600.0),
                    'd' => Some(num * 86400.0),
                    'w' => Some(num * 7.0 * 86400.0),
                    'm' => Some(num * 30.0 * 86400.0),
                    'y' => Some(num * 365.0 * 86400.0),
                    _ => None,
                };
                if let Some(sc) = secs {
                    return Ok(Some(now - sc));
                }
            }
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(&s, "%Y-%m-%d") {
        if let Some(naive_dt) = d.and_hms_opt(0, 0, 0) {
            let ts = Local
                .from_local_datetime(&naive_dt)
                .earliest()
                .map(|dt| dt.timestamp() as f64)
                .unwrap_or_else(|| naive_dt.and_utc().timestamp() as f64);
            return Ok(Some(ts));
        }
    }
    bail!("invalid `since` format `{raw}` (expected e.g. 30d, 2w, 6m, 1y, 12h, or YYYY-MM-DD)")
}

/// Resolve the decision window once so ranking and extraction use the same instant.
#[derive(Clone, Copy, Debug, Default)]
pub struct DecisionRange {
    since: Option<f64>,
    before: Option<chrono::DateTime<Local>>,
}

impl DecisionRange {
    pub fn parse(since: Option<&str>, before: Option<&str>) -> Result<Self> {
        let since = parse_since_strict(since)?;
        let Some(raw) = before else {
            return Ok(Self {
                since,
                before: None,
            });
        };
        let day = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
            .ok()
            .filter(|d| raw.len() == 10 && raw == d.to_string() && !raw.starts_with("0000"))
            .ok_or_else(|| anyhow::anyhow!("invalid `before` date (expected YYYY-MM-DD)"))?;
        let midnight = day.and_time(chrono::NaiveTime::MIN);
        let cutoff = Local
            .from_local_datetime(&midnight)
            .earliest()
            // A forward clock change can return the previous offset at the
            // exact transition. Reject a midnight that cannot round-trip.
            .filter(|dt| dt.to_utc().with_timezone(&Local).naive_local() == midnight)
            .ok_or_else(|| anyhow::anyhow!("invalid local midnight for `before`"))?;
        if since.is_some_and(|start| start >= cutoff.timestamp() as f64) {
            bail!("`since` must be earlier than `before`");
        }
        Ok(Self {
            since,
            before: Some(cutoff),
        })
    }

    fn contains(self, ts: Option<f64>) -> bool {
        let Some(ts) = ts else {
            return self.since.is_none() && self.before.is_none();
        };
        self.since.is_none_or(|start| ts >= start)
            && self.before.is_none_or(|end| ts < end.timestamp() as f64)
    }
}

/// Proper FTS5 string quoting: escape `"` as `""` and wrap in quotes so operators/colons are safe.
fn quote_fts_term(t: &str) -> Option<String> {
    let trimmed = t.trim();
    if trimmed.is_empty() {
        return None;
    }
    let escaped = trimmed.replace('"', "\"\"");
    Some(format!("\"{escaped}\""))
}

fn build_fts_or_query(terms: &[String]) -> Option<String> {
    let quoted: Vec<String> = terms.iter().filter_map(|t| quote_fts_term(t)).collect();
    if quoted.is_empty() {
        None
    } else {
        Some(quoted.join(" OR "))
    }
}

mod candidates;
mod context;
mod decisions;
pub(crate) mod frequencies;
mod reference;
use candidates::{Candidates, Pass};
pub use context::{
    candidate_kind, project_brief, project_context, ContextReport, IndexSnapshot, ProjectBrief,
};
pub use decisions::{
    all_decision_pages, decision_page, filtered_inbox_page, inbox_defaults, inbox_page,
    project_decisions, project_inbox, project_status, update_checkpoint, update_inbox,
    update_inbox_in_scope, ChangeReason, CheckpointReceipt, DayCount, DecisionCursor, DecisionDays,
    DecisionOverview, DecisionPage, DecisionReport, DecisionStatus, DecisionView, EmptyReason,
    Event as DecisionEvent, EvidenceStats, InboxChange, InboxCoverage, InboxEmpty, InboxExcerpt,
    InboxFilter, InboxId, InboxMatch, InboxQuery, InboxSummary, InboxUpdate, InboxView, ItemDetail,
    Kind as DecisionKind, SnoozeUntil, StatusItem, TermCount, TermDiagnosis, TermReason,
    UnshownReason, UnshownTerm,
};
pub(crate) use decisions::{
    prepare_inbox_spans, refresh_inbox_spans, validate_checkpoints, validate_marks,
};
pub use reference::{show_at, Reference};

/// Default candidate count and text budget. Explicit limits override each independently.
pub fn decision_defaults(deep: bool) -> (usize, usize) {
    if deep {
        (12, 6000)
    } else {
        (6, 2000)
    }
}

struct SearchFilters<'a> {
    range: DecisionRange,
    agent: Option<&'a str>,
    scope: Option<workspace::Scope>,
    tag: Option<&'a str>,
}

/// Apply the same workspace, tag, client and time bounds to every candidate
/// query, before ordering or pagination.
fn build_filter_clauses(filters: &SearchFilters, params_out: &mut Vec<SqlValue>) -> Vec<String> {
    let mut clauses = Vec::new();
    if let Some(st) = filters.range.since {
        params_out.push(SqlValue::Real(st));
        clauses.push(format!("s.end_ts >= ?{}", params_out.len()));
    }
    // A session that crosses midnight can still contain relevant older turns.
    if let Some(end) = filters.range.before {
        params_out.push(SqlValue::Real(end.timestamp() as f64));
        clauses.push(format!("s.start_ts < ?{}", params_out.len()));
    }
    if let Some(a) = filters.agent {
        let trimmed = a.trim().to_ascii_lowercase();
        if !trimmed.is_empty() {
            params_out.push(SqlValue::Text(trimmed));
            clauses.push(format!("lower(s.agent) = ?{}", params_out.len()));
        }
    }
    if let Some(scope) = &filters.scope {
        clauses.push(scope.clause(params_out));
    }
    if let Some(t) = filters.tag {
        let trimmed = t.trim().to_lowercase();
        if !trimmed.is_empty() {
            params_out.push(SqlValue::Text(trimmed));
            let idx = params_out.len();
            clauses.push(format!(
                "(EXISTS (SELECT 1 FROM json_each(s.tags_json) WHERE lower(value) = ?{idx}) OR EXISTS (SELECT 1 FROM json_each(s.entities_json) WHERE lower(value) = ?{idx}))"
            ));
        }
    }
    clauses
}

/// FTS5 requires bm25() to run on the matching row, before any aggregation.
/// Merge overlapping chunks by session, keeping only the strongest hit.
fn run_fts_candidates(
    db: &Database,
    root: &Path,
    lock: &KbReadLock,
    fts_query: &str,
    filters: &SearchFilters,
    primary: Option<Vec<u8>>,
    push: &mut impl FnMut(&[(i64, f64)]),
) -> Result<frequencies::Postings> {
    let mut evidence = frequencies::Postings::default();
    let mut values = vec![SqlValue::Text(fts_query.to_string())];
    let filters = build_filter_clauses(filters, &mut values);
    let filter_sql = filters
        .iter()
        .map(|f| format!(" AND {f}"))
        .collect::<String>();
    let score = frequencies::BM25;
    let can_split = filters.is_empty() && lock.is_held();
    // When the session keys fill [1,max] and every chunk ID is positive,
    // a positive posting maps directly to its session. Probe for a miss
    // before counting rows. Any hole, redirect or filter needs the joins.
    let dense = if can_split {
        let mut probe = db.conn.prepare_cached(
            "SELECT CASE
                WHEN NOT EXISTS(SELECT 1 FROM sessions_fts WHERE sessions_fts MATCH ?1) THEN 0
                WHEN (SELECT min(doc_id) FROM sessions) IS 1
                    AND (SELECT count(*) FROM sessions)=(SELECT max(doc_id) FROM sessions)
                    AND NOT EXISTS(SELECT 1 FROM session_chunks WHERE chunk_id<=0)
                THEN (SELECT max(doc_id) FROM sessions)
             END",
        )?;
        probe.query_row([fts_query], |r| r.get::<_, Option<i64>>(0))?
    } else {
        None
    };
    if dense == Some(0) {
        evidence.miss(fts_query);
        return Ok(evidence);
    }
    // The primary bitmap can address only positive, unredirected rowids.
    // Keep every chunk, including one whose parent only matches a synonym.
    // An incomplete projection can require validating JSON outside the page.
    let mask = if let (Some(bitmap), Some(max)) = (primary, dense) {
        if rank::complete_projection(db, max) {
            values.push(SqlValue::Blob(bitmap));
            " AND (rowid <= 0 OR substr(?2,rowid,1)=x'01')"
        } else {
            ""
        }
    } else {
        ""
    };
    if let Some(max) = dense {
        let accept = match values.get(1) {
            Some(SqlValue::Blob(value)) => Some(value.as_slice()),
            _ => None,
        };
        if let Ok(Some(results)) =
            frequencies::grouped(&mut evidence, &db.conn, max, fts_query, accept, score)
        {
            push(&results);
            return Ok(evidence);
        }
    }
    let sql = if let Some(max) = dense {
        // Only negative rowids require a chunk lookup. A missing chunk
        // resolves to 0, which cannot be a session under this guard.
        format!(
            "SELECT rowid, CASE WHEN rowid>0 THEN rowid ELSE coalesce(
                (SELECT s.doc_id FROM session_chunks c JOIN sessions s ON s.doc_id=c.doc_id
                 WHERE c.chunk_id=-sessions_fts.rowid),0)
                END, {score}
             FROM sessions_fts WHERE sessions_fts MATCH ?1 AND rowid<={max}{mask}"
        )
    } else {
        format!(
            "SELECT sessions_fts.rowid, s.doc_id, {score}
             FROM sessions_fts
             LEFT JOIN session_chunks c ON c.chunk_id = -sessions_fts.rowid
             JOIN sessions s ON s.doc_id = COALESCE(c.doc_id, sessions_fts.rowid)
             WHERE sessions_fts MATCH ?1{filter_sql}"
        )
    };
    let mut emit = |id: i64, score| {
        if dense.is_none() || id > 0 {
            push(&[(id, score)]);
        }
    };
    let mut ordered = sql.clone();
    if can_split {
        ordered.push_str(" ORDER BY sessions_fts.rowid");
    }
    let mut stmt = db.conn.prepare(&ordered)?;
    let mut rows = stmt
        .query_map(rusqlite::params_from_iter(&values), fts_row)?
        .peekable();
    if can_split {
        // Do not pay for a second connection on selective queries. Split
        // only the unread suffix of a broad posting list on a large archive.
        let mut last = 0;
        for _ in 0..256 {
            let Some(row) = rows.next() else {
                return Ok(evidence);
            };
            let (rowid, doc, score) = row?;
            last = rowid;
            emit(doc, score);
        }
        let max = match dense {
            Some(bound) => bound,
            None => db
                .conn
                .query_row("SELECT coalesce(max(doc_id),0) FROM sessions", [], |r| {
                    r.get(0)
                })?,
        };
        if max >= 4096 && last < max / 2 && rayon::current_num_threads() > 1 {
            let cut = max / 2 + last.max(0) / 2;
            let read_suffix = || -> Result<Vec<_>> {
                let reader = Database::open_for_search(root, lock)?;
                reader.ensure_consistent_for_read(root)?;
                let base = if dense.is_some() {
                    format!(
                        "SELECT rowid, rowid, {score} FROM sessions_fts
                        WHERE sessions_fts MATCH ?1 AND rowid <= {max}{mask}"
                    )
                } else {
                    sql
                };
                let cut_param = values.len() + 1;
                let mut query = reader
                    .conn
                    .prepare(&format!("{base} AND sessions_fts.rowid > ?{cut_param}"))?;
                let lower = SqlValue::Integer(cut);
                let params = values.iter().chain([&lower]);
                let data = query
                    .query_map(rusqlite::params_from_iter(params), fts_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(data)
            };
            let mut suffix = None;
            rayon::in_place_scope(|scope| -> Result<()> {
                scope.spawn(|_| suffix = Some(read_suffix()));
                while let Some(row) = rows.next_if(|r| !matches!(r,Ok((id,_,_)) if *id>cut)) {
                    let (_, doc, score) = row?;
                    emit(doc, score);
                }
                Ok(())
            })?;
            // The original cursor is parked on the first unconsumed row.
            // Resume it normally if the extra connection was unavailable.
            if let Some(Ok(matches)) = suffix {
                for (_, doc, score) in matches {
                    emit(doc, score);
                }
                return Ok(evidence);
            }
        }
    }
    for row in rows {
        let (_, doc, score) = row?;
        emit(doc, score);
    }
    Ok(evidence)
}

fn fts_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, i64, f64)> {
    Ok((row.get(0)?, row.get(1)?, row.get::<_, f64>(2)?.max(0.0)))
}

const TITLE_BONUS: f64 = 0.60;
const SUMMARY_BONUS: f64 = 0.25;
const TERMS_BONUS: f64 = 0.35;

fn recency_boost(ref_ts: f64, end: f64) -> f64 {
    let age_days = ((ref_ts - end).max(0.0)) / 86400.0;
    1.0 + 0.35 * (-age_days / 90.0).exp()
}

#[derive(Default)]
struct Candidate {
    tier: u8,
    synonym: f64,
    bm25: f64,
    coverage: usize,
    last_concept: usize,
    symbols: usize,
}

// SQLite substr() uses a one-based offset on a blob. Avoid a large sparse
// allocation for archives with holes or a high AUTOINCREMENT watermark.
fn primary_bitmap(candidates: &Candidates) -> Option<Vec<u8>> {
    let len = usize::try_from(candidates.keys().max()?).ok()?;
    if len > candidates.len().saturating_mul(16) || len > 16 * 1024 * 1024 {
        return None;
    }
    let mut bits = vec![0; len];
    for id in candidates.keys() {
        let n = usize::try_from(id).ok()?.checked_sub(1)?;
        bits[n] = 1;
    }
    Some(bits)
}

/// A long session can accumulate many unrelated matches. Reward distinct
/// concepts in its title or a single conclusion, without counting aliases
/// twice. Short queries retain the strict all-concepts-first ordering.
fn focus_score<'a>(
    candidate: &Candidate,
    groups: &[QueryConcept],
    title: &str,
    conclusions: impl FnOnce() -> &'a str,
) -> usize {
    let base = candidate.coverage * 2;
    // A single literal title word must never tie a bilingual match for two
    // different concepts, even when the question contains a third modifier.
    if groups.len() < 3 || candidate.coverage < 2 {
        return base;
    }
    let count = |text: &str| groups.iter().filter(|g| g.matches(text)).count();
    let headline = count(title).min(2);
    let local = conclusions().lines().map(count).max().unwrap_or(0).min(3);
    base + 2 * headline + local.saturating_sub(1)
}

/// Count each concept once across all indexed chunks. Only candidate IDs that
/// passed the SQL filters can receive votes. No source text is loaded here.
fn count_concepts(
    db: &Database,
    groups: &[QueryConcept],
    candidates: &mut Candidates,
    evidence: &frequencies::Postings,
) -> Result<()> {
    if candidates.len() < 2 || (groups.len() == 1 && !groups[0].exact_symbol) {
        return Ok(());
    }
    for (index, group) in groups.iter().enumerate() {
        let Some(query) = build_fts_or_query(&group.terms) else {
            continue;
        };
        let mut sql = String::from(
            "SELECT CASE WHEN rowid>0 AND NOT EXISTS(
                SELECT 1 FROM session_chunks WHERE chunk_id<=0
             ) THEN rowid ELSE coalesce(
                (SELECT doc_id FROM session_chunks WHERE chunk_id=-sessions_fts.rowid),rowid)
             END FROM sessions_fts
             WHERE sessions_fts MATCH ?1",
        );
        let mut values = vec![query];
        if group.exact_symbol && group.terms[0].contains(['.', '_', '-']) {
            // unicode61 treats SQLITE_BUSY and “sqlite busy” as the same
            // phrase. Check the indexed token spelling only for these matches.
            sql.push_str(
                " AND instr(replace(' ' || concat_ws(' ', title_tok, tags_tok, prompts_tok,
                  conclusions_tok, artifacts_tok, body_tok) || ' ', '. ', ' '), ?2) > 0",
            );
            values.push(format!(" {} ", group.terms[0]));
        }
        let mut vote = |doc_id: i64| {
            if let Some(candidate) = candidates.get_mut(&doc_id) {
                // A session may match in several non-adjacent chunks.
                // Use one marker per candidate instead of a DISTINCT
                // temporary B-tree for every concept.
                if candidate.last_concept == index + 1 {
                    return;
                }
                candidate.last_concept = index + 1;
                candidate.coverage += 1;
                candidate.symbols += usize::from(group.exact_symbol);
            }
        };
        // Positive IDs have no chunk redirect on the dense path. Keep
        // the lookup for every negative row, including disjoint chunks.
        if values.len() == 1 && evidence.apply(&group.terms, &mut vote) {
            sql.push_str(" AND rowid<=0");
        }
        let mut stmt = db.conn.prepare_cached(&sql)?;
        let ids = stmt.query_map(rusqlite::params_from_iter(&values), |row| {
            row.get::<_, i64>(0)
        })?;
        for doc_id in ids {
            vote(doc_id?);
        }
    }
    Ok(())
}

/// Use the same winning source as full mode. A discarded copy must never
/// produce a result that the user cannot open.
pub fn run_search(
    cfg: &Config,
    kb_root: &Path,
    opts: &SearchOptions,
) -> Result<(Vec<SearchHit>, Vec<String>, Vec<String>)> {
    let page = search_page(cfg, kb_root, opts)?;
    Ok((page.hits, page.primary, page.synonyms))
}

// The inbox needs only identity and effective workspace before opening
// the selected source records. Do not also decode prompts and artifacts.
fn recent_sessions(
    db: &Database,
    filters: &SearchFilters,
    limit: usize,
    offset_sql: i64,
) -> Result<Vec<(i64, String, String)>> {
    session_rows(db, filters, limit, offset_sql, None)
}

fn session_rows(
    db: &Database,
    filters: &SearchFilters,
    limit: usize,
    offset_sql: i64,
    hints: Option<&[i64]>,
) -> Result<Vec<(i64, String, String)>> {
    let mut bind_vals: Vec<SqlValue> = Vec::new();
    let mut where_parts = build_filter_clauses(filters, &mut bind_vals);
    if let Some(ids) = hints {
        bind_vals.push(SqlValue::Text(serde_json::to_string(ids)?));
        where_parts.push(format!(
            "s.doc_id IN (SELECT value FROM json_each(?{}))",
            bind_vals.len()
        ));
    }
    bind_vals.push(SqlValue::Integer(limit as i64));
    let lim_idx = bind_vals.len();
    bind_vals.push(SqlValue::Integer(offset_sql));
    let off_idx = bind_vals.len();
    let where_sql = if where_parts.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_parts.join(" AND "))
    };
    let sql = format!(
        "SELECT s.doc_id, s.canonical_id, s.cwd FROM sessions s {where_sql}
         ORDER BY s.end_ts DESC, s.canonical_id ASC LIMIT ?{lim_idx} OFFSET ?{off_idx}"
    );
    let mut stmt = db.conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(&bind_vals), |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

enum SearchMode {
    Search,
    Preview,
    Context,
    Decisions(DecisionRange),
}

pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    pub primary: Vec<String>,
    pub synonyms: Vec<String>,
    pub empty_hint: String,
    has_more: bool,
    // Reuse the actual query expansion when checking a preview against
    // the quoted message. Session-wide matches may span unrelated turns.
    concepts: Vec<QueryConcept>,
    direct_answer: bool,
}

impl SearchPage {
    /// Keep lookup and metering keys private when exporting search results.
    pub fn into_public_hits(mut self) -> Vec<SearchHit> {
        for hit in &mut self.hits {
            let public = reference::display_id(&hit.canonical_id);
            if public != hit.canonical_id {
                hit.id = public.clone();
                hit.canonical_id = public;
            }
        }
        self.hits
    }

    pub fn report(&self, elapsed_ms: u128) -> String {
        if !self.empty_hint.is_empty() {
            return format!("未命中（{elapsed_ms} ms）。{}", self.empty_hint);
        }
        format_search_report(&self.hits, &self.primary, &self.synonyms, elapsed_ms)
    }
}

pub fn search_page(cfg: &Config, root: &Path, opts: &SearchOptions) -> Result<SearchPage> {
    search(cfg, root, opts, SearchMode::Search)
}

/// Report callers hold the gate's shared lock across both operations.
/// Keep the two errors distinct so MCP can identify a failed source check.
pub fn search_page_with_snapshot(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    lock: &KbReadLock,
) -> (Result<SearchPage>, Result<IndexSnapshot>) {
    search_and_check(cfg, root, opts, lock, SearchMode::Search)
}

fn search_and_check(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    lock: &KbReadLock,
    mode: SearchMode,
) -> (Result<SearchPage>, Result<IndexSnapshot>) {
    // Each request still discovers and re-stats every source independently.
    // Do not retain a directory listing, a SQLite handle or results across
    // requests. Without a shared lock keep the original read order.
    let snapshot = || IndexSnapshot::read(cfg, root);
    let preview = matches!(mode, SearchMode::Preview);
    let page = || search(cfg, root, opts, mode);
    if lock.is_held()
        && root
            .join("_system/engram.db")
            .metadata()
            .is_ok_and(|meta| meta.len() >= 2 * 1024 * 1024)
    {
        let (snapshot, page) = rayon::join(snapshot, page);
        (page, snapshot)
    } else if preview {
        let snapshot = snapshot();
        (page(), snapshot)
    } else {
        (page(), snapshot())
    }
}

fn search(
    cfg: &Config,
    kb_root: &Path,
    opts: &SearchOptions,
    mode: SearchMode,
) -> Result<SearchPage> {
    let range = match mode {
        SearchMode::Decisions(range) => range,
        _ => DecisionRange::parse(opts.since.as_deref(), None)?,
    };
    let read_lock = KbReadLock::acquire(kb_root)?;
    let (db, quiet) = Database::locked_reader(kb_root, &read_lock)?;
    db.ensure_consistent_for_read(kb_root)?;
    let preview = matches!(mode, SearchMode::Preview);
    let keyword_search = matches!(mode, SearchMode::Search | SearchMode::Preview);
    let limit = if preview { 1 } else { opts.limit.clamp(1, 100) };
    let offset = opts.offset;
    let offset_sql = i64::try_from(offset).map_err(|_| anyhow::anyhow!("offset is too large"))?;
    let bindings = Bindings::load(&db)?;
    let workspace = Workspace::history(cfg, opts.cwd.as_deref().unwrap_or_default());
    let filters = SearchFilters {
        range,
        agent: opts.agent.as_deref(),
        scope: workspace.scope(&db, &bindings)?,
        tag: opts.tag.as_deref(),
    };

    let empty_hint = |empty: bool| {
        if keyword_search && empty {
            workspace::empty_hint(&db, &bindings, &filters, opts)
        } else {
            Ok(String::new())
        }
    };
    if opts.role.is_some() && (!keyword_search || opts.query.trim().is_empty()) {
        bail!("role requires a keyword search");
    }
    // Empty query -> direct filtered SQL pagination with LIMIT + OFFSET (never loads entire DB!)
    if opts.query.trim().is_empty() {
        let doc_ids = recent_sessions(&db, &filters, limit, offset_sql)?
            .into_iter()
            .map(|row| row.0)
            .collect::<Vec<_>>();
        let mut map = db.load_sessions_by_doc_ids(&doc_ids)?;
        let hits: Vec<SearchHit> = doc_ids
            .into_iter()
            .filter_map(|id| map.remove(&id))
            .map(|s| {
                let snip = s
                    .conclusions
                    .first()
                    .map(|c| format!("[{}] {}", c.kind, clip_str(&c.text, 200)))
                    .or_else(|| s.prompts.first().map(|p| clip_str(p, 200)))
                    .unwrap_or_default();
                session_to_hit(
                    &bindings,
                    s,
                    0,
                    0.0,
                    0.0,
                    1.0,
                    1.0,
                    Vec::new(),
                    "recent".to_string(),
                    snip,
                )
            })
            .collect();
        return Ok(SearchPage {
            empty_hint: empty_hint(hits.is_empty())?,
            hits,
            primary: vec![],
            synonyms: vec![],
            concepts: vec![],
            direct_answer: false,
            has_more: false,
        });
    }

    let tokenizer = Tokenizer::new(&cfg.domain_words, &cfg.synonyms);
    // Tie recency to the archive so the same two pages cannot drift between requests.
    let ref_ts = db.max_session_end_ts()?.max(1.0);
    let speaker = keyword_search
        .then(|| snippet::speaker_query(&opts.query))
        .flatten()
        .filter(|(role, _)| opts.role.is_none_or(|required| required == *role));
    let preferred = opts.role.or_else(|| speaker.map(|(role, _)| role));
    let topic = match mode {
        SearchMode::Decisions(_) => decisions::subject(&opts.query),
        _ => speaker.map_or(opts.query.as_str(), |(_, topic)| topic),
    };
    let expanded = tokenizer.expand_query(topic);
    let groups = tokenizer.concepts(&expanded, opts.use_synonyms);
    let primary_terms = expanded.primary_terms;
    let synonym_terms = if opts.use_synonyms {
        expanded.synonym_terms
    } else {
        Vec::new()
    };

    let pool = match mode {
        SearchMode::Context => 8,
        SearchMode::Decisions(_) => 24,
        SearchMode::Search | SearchMode::Preview => limit,
    };
    // Include a lookahead for the next page and the entire reranking pool,
    // including offsets beyond the first 1,000 matches.
    let keep = offset.saturating_add(pool + 1).max(8);
    let raw_low = expanded.raw.to_lowercase();
    // Only ordinary search is looking for quoted text. Context and decision
    // ranking must still prefer answers and corrections over repeated questions.
    // A mixed-language quote may cut both identifiers in half, leaving
    // no whole FTS token. Check the short prompt samples even on full pages
    // in that case. Never open every source record for this check.
    let cjk = raw_low.chars().filter(|&c| is_cjk(c)).count();
    let mixed = keyword_search
        && cjk >= 2
        && raw_low.bytes().any(|c| c.is_ascii_alphanumeric())
        && raw_low
            .chars()
            .all(|c| is_cjk(c) || c.is_ascii_alphanumeric());
    let literal = keyword_search
        && !raw_low.contains(['?', '？'])
        && (mixed || cjk >= 4 || raw_low.split_whitespace().nth(1).is_some());

    let mut cand_map = Candidates::default();

    // Filter indexed terms in the requested column before scoring. Confirm
    // them against the actual message before consuming a position on a page.
    let scoped_fts = |query: String| match opts.role {
        Some(Role::Prompt) => format!("prompts_tok: ({query})"),
        Some(Role::Assistant) => format!("body_tok: ({query})"),
        None => query,
    };
    // A miss only needs a handful of pages. Map on the first large result
    // set and keep the mapping for subsequent scans on this connection.
    let mut until_map: usize = if quiet { 32 } else { 0 };
    let mut evidence = frequencies::Postings::default();
    let mut scan_fts = |query: &str, primary, map: &mut Candidates, pass: Pass| {
        run_fts_candidates(
            &db,
            kb_root,
            &read_lock,
            query,
            &filters,
            primary,
            &mut |rows| {
                if until_map > 0 {
                    until_map = until_map.saturating_sub(rows.len());
                    if until_map == 0 {
                        db.map_search_pages();
                    }
                }
                map.apply(pass, rows);
            },
        )
    };

    // Tier 3: Primary FTS5 BM25
    if let Some(fts_q) = build_fts_or_query(&primary_terms) {
        evidence = scan_fts(&scoped_fts(fts_q), None, &mut cand_map, Pass::Primary)?;
    }

    // One maximum per session and tier, including non-adjacent chunks.
    // Finish the primary score once, after seeing every synonym posting.
    if let Some(syn_q) = build_fts_or_query(&synonym_terms) {
        // In a plain, single-concept search, every primary match precedes
        // every synonym-only match. Only prune if the entire requested
        // prefix is already present. Synonyms can still change the scores
        // and ordering of those primary matches.
        let primary = if keyword_search
            && preferred.is_none()
            && !literal
            && groups.len() == 1
            && !groups[0].exact_symbol
            && cand_map.len() >= keep.max(128)
            && read_lock.is_held()
        {
            primary_bitmap(&cand_map)
        } else {
            None
        };
        let alias_terms = scan_fts(&scoped_fts(syn_q), primary, &mut cand_map, Pass::Synonym)?;
        evidence.extend(alias_terms);
        for hit in cand_map.values_mut() {
            hit.bm25 += hit.synonym * 0.20;
        }
    }

    let excluded = decisions::outside_window(&db, cand_map.keys(), range, &groups, &raw_low)?;
    for id in &excluded {
        cand_map.remove(id);
    }
    count_concepts(&db, &groups, &mut cand_map, &evidence)?;
    // A question such as "…后来做了哪些修改？" carries an action as
    // well as a subject. Let it rank existing subject hits, without ever
    // introducing an unrelated session that only mentions the action.
    let question = (matches!(mode, SearchMode::Decisions(_))
        && topic != opts.query.trim()
        && cand_map.len() > limit)
        .then(|| tokenizer.expand_query(&opts.query))
        .filter(|full| full.primary_terms != primary_terms);
    if let Some(full) = &question {
        // Use one BM25 score per matching chunk. Summing independent
        // maxima would reward two words from entirely different turns.
        if let Some(query) = build_fts_or_query(&full.primary_terms) {
            scan_fts(&query, None, &mut cand_map, Pass::Question)?;
        }
    }

    let required_symbols = groups.iter().filter(|g| g.exact_symbol).count();
    let question_low = question.as_ref().map(|q| q.raw.to_lowercase());
    let phrase = question_low.as_deref().unwrap_or(&raw_low);
    let scoring_terms = question
        .as_ref()
        .map_or(&primary_terms, |q| &q.primary_terms);
    let no_fts = cand_map.is_empty();
    // Look ahead in the ranking without decoding another transcript.
    let need_fallback = cand_map.len() < offset.saturating_add(limit + usize::from(preview));
    if need_fallback || mixed || opts.role.is_some() {
        let scan = if no_fts {
            Scan::WithSource
        } else if need_fallback || opts.role.is_some() {
            Scan::Summary
        } else {
            Scan::Prompts
        };
        let mut fallback =
            run_substring_fallback_candidates(&db, &raw_low, &primary_terms, &filters, scan)?;
        fallback.retain(|id| !excluded.contains(id) && !cand_map.contains_key(id));
        let outside =
            decisions::outside_window(&db, fallback.iter().copied(), range, &groups, &raw_low)?;
        for doc_id in fallback.into_iter().filter(|id| !outside.contains(id)) {
            cand_map.insert(
                doc_id,
                Candidate {
                    tier: 1,
                    bm25: 1.0,
                    ..Default::default()
                },
            );
        }
    }

    let mut doc_ids: Vec<i64> = cand_map.keys().collect();
    // Keep neighboring rows in the same batch, regardless of hash iteration order.
    doc_ids.sort_unstable();

    // Keep only scores in memory across the full set. Defer quote verification
    // until we know whether the indexed samples already contain the phrase.
    struct Ranked {
        doc_id: i64,
        canonical_id: String,
        end: f64,
        literal: bool,
        update: Option<i64>,
        speaker_match: bool,
        symbols: usize,
        coverage: usize,
        tier: u8,
        score: f64,
        bm25: f64,
        recency: f64,
        cwd: f64,
    }
    let score = |s: rank::Input<'_>| {
        let (doc_id, canonical_id, source_cwd, end) = s.metadata();
        let candidate = &cand_map[&doc_id];
        let title_low = s.title();
        let prompts_low = std::cell::LazyCell::new(|| s.prompts());
        let concl_low = std::cell::LazyCell::new(|| s.conclusions());
        let tags_low = std::cell::LazyCell::new(|| s.tags());
        let in_title = title_low.contains(phrase);
        let check_body = !in_title || literal || preferred.is_some();
        let in_prompt =
            check_body && opts.role != Some(Role::Assistant) && prompts_low.contains(phrase);
        let in_summary = in_prompt
            || (check_body
                && if let Some(role) = opts.role {
                    s.original()
                        .expect("role queries use full sessions")
                        .conclusions
                        .iter()
                        .any(|c| {
                            c.origin.is_some_and(|o| o.role == role)
                                && c.text.to_lowercase().contains(phrase)
                        })
                } else {
                    concl_low.contains(phrase)
                });
        let mut bonus = 1.0;
        if in_title {
            bonus += TITLE_BONUS;
        } else if in_summary {
            bonus += SUMMARY_BONUS;
        }
        if !scoring_terms.is_empty()
            && scoring_terms.iter().all(|t| {
                title_low.contains(t.as_str())
                    || prompts_low.contains(t.as_str())
                    || concl_low.contains(t.as_str())
                    || tags_low.contains(t.as_str())
            })
        {
            bonus += TERMS_BONUS;
        }

        let cwd = bindings.get(canonical_id).unwrap_or(source_cwd);
        let cwd_boost = if workspace.exact(cwd) { 1.15 } else { 1.0 };

        let recency_boost = recency_boost(ref_ts, end);

        // Never move a page-dependent substring fallback ahead of a
        // previously shown hit. Mixed prompt matches are always probed.
        let in_tail = opts.role != Some(Role::Prompt)
            && (preferred == Some(Role::Assistant) || (literal && !in_summary))
            && s.original().is_some_and(|full| {
                full.asst_tail
                    .iter()
                    .any(|a| a.to_lowercase().contains(phrase))
            });
        let stable = candidate.tier > 1 || no_fts || opts.role.is_some();
        let exact_phrase = if mixed && in_prompt {
            true
        } else if literal && stable && candidate.symbols >= required_symbols {
            in_summary || in_tail
        } else {
            false
        };
        Ranked {
            doc_id,
            end,
            literal: exact_phrase,
            update: if stable && preferred == Some(Role::Prompt) {
                context::latest_update(
                    s.original().expect("speaker queries use full sessions"),
                    &groups,
                    &raw_low,
                )
            } else {
                None
            },
            speaker_match: stable
                && match preferred {
                    Some(Role::Prompt) => in_prompt,
                    Some(Role::Assistant) => in_tail,
                    None => false,
                },
            canonical_id: canonical_id.to_owned(),
            symbols: candidate.symbols,
            coverage: focus_score(candidate, &groups, &title_low, || &concl_low),
            tier: candidate.tier,
            score: candidate.bm25 * bonus * recency_boost * cwd_boost,
            bm25: candidate.bm25,
            recency: (recency_boost * 100.0).round() / 100.0,
            cwd: cwd_boost,
        }
    };

    // Role selection requires individual turns. For ordinary queries the
    // projection can skip assistant previews only on a proven literal miss.
    let projected =
        (preferred.is_none() && !phrase.is_empty()).then_some(if literal { phrase } else { "" });
    let compare = |a: &Ranked, b: &Ranked| {
        b.literal
            .cmp(&a.literal)
            .then_with(|| b.speaker_match.cmp(&a.speaker_match))
            .then_with(|| b.update.cmp(&a.update))
            .then_with(|| b.symbols.cmp(&a.symbols))
            .then_with(|| b.coverage.cmp(&a.coverage))
            .then_with(|| b.tier.cmp(&a.tier))
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| b.end.total_cmp(&a.end))
            .then_with(|| a.canonical_id.cmp(&b.canonical_id))
    };
    // Only these queries have no role boost, no workspace boost and a
    // coverage key determined entirely by postings. Longer questions
    // require title and within-conclusion evidence for that key.
    let plan = if preferred.is_none()
        && keyword_search
        && !mixed
        && groups.len() <= 2
        && keep <= 128
        && cand_map.len() >= rank::bounds::MIN_CANDIDATES
        && matches!(workspace, Workspace::All)
        && read_lock.is_held()
        && !need_fallback
    {
        rank::bounds::plan(
            &db,
            &doc_ids,
            &cand_map,
            (phrase, scoring_terms),
            literal,
            ref_ts,
            keep,
        )
        .unwrap_or(None)
    } else {
        None
    };
    let mut scored = Vec::with_capacity(plan.as_ref().map_or(cand_map.len(), |p| p.first.len()));
    let partial = plan.is_some();
    let read = |ids: &[i64], out: &mut Vec<_>| {
        rank::score_all(&db, kb_root, &read_lock, ids, projected, score, out)
    };
    let single_batch = if let Some(plan) = plan {
        read(&plan.first, &mut scored)?;
        if scored.len() >= keep {
            let (_, kth, _) = scored.select_nth_unstable_by(keep - 1, compare);
            let rest = plan.rest(
                (kth.literal, kth.symbols, kth.coverage, kth.tier),
                kth.score,
            );
            if !rest.is_empty() {
                read(&rest, &mut scored)?;
            }
        } else {
            scored.clear();
            read(&doc_ids, &mut scored)?;
        }
        None
    } else {
        read(&doc_ids, &mut scored)?
    };
    // A complete quote in the indexed samples already gives the default
    // search a reliable lead. With a speaker preference verify that role.
    // A speaker question can contain just one technical name. The indexed
    // assistant samples omit the middle of long replies; verify those names
    // in the same bounded shortlist as multi-word quotations.
    let speaker_symbol = speaker.is_some() && required_symbols > 0;
    let verified = if (literal || speaker_symbol)
        && !no_fts
        && (preferred.is_some() || !scored.iter().any(|r| r.literal))
    {
        // Only the default assistant verification can use this proof.
        // Speaker preferences and unguarded readers retain the full path.
        let skip = preferred.is_none()
            && partial
            && read_lock.is_held()
            && substring::blocks::no_answer_phrase(&db, &raw_low).unwrap_or(false);
        let positions = if skip {
            HashMap::new()
        } else {
            quote::verify(
                &db,
                &filters,
                &tokenizer,
                &raw_low,
                preferred.unwrap_or(Role::Assistant),
                if partial { doc_ids.len() } else { scored.len() },
            )?
        };
        // A quote verified in a long source can promote a row even when
        // the indexed samples ruled out a literal match. Restore any such
        // row before assigning its quote position and final score.
        if partial && !positions.is_empty() {
            let missing: Vec<_> = positions
                .keys()
                .copied()
                .filter(|id| cand_map.contains_key(id) && !scored.iter().any(|r| r.doc_id == *id))
                .collect();
            if !missing.is_empty() {
                read(&missing, &mut scored)?;
            }
        }
        for candidate in &mut scored {
            if candidate.tier > 1 && positions.contains_key(&candidate.doc_id) {
                candidate.literal = literal;
                candidate.speaker_match = preferred.is_some();
            }
        }
        positions
    } else {
        HashMap::new()
    };
    // With only FTS hits and no role filter, the choice and question
    // rerankers only inspect the first six or eight hits. Select the whole
    // requested prefix, including those hits and a pagination lookahead.
    // All surviving candidates have been validated and scored. The unique
    // canonical ID breaks ties, so selection cannot split an equal group.
    if scored.len() > keep.saturating_mul(2)
        && opts.role.is_none()
        && scored.iter().all(|r| r.tier > 1)
    {
        scored.select_nth_unstable_by(keep, compare);
        scored.truncate(keep);
    }
    scored.sort_unstable_by(compare);

    let terms = collect_search_terms(&raw_low, &primary_terms, &synonym_terms);
    if keyword_search
        && preferred.is_none()
        && (raw_low.contains("还是") || raw_low.contains(" or "))
        && required_symbols > 0
        && !scored.iter().any(|r| r.literal)
    {
        // Choice questions often repeat a symbol throughout a thread. Prefer
        // the answer discussing the alternatives together over scattered hits.
        let pool = scored
            .iter()
            .take(6)
            .take_while(|r| r.tier > 1 && r.symbols >= required_symbols)
            .map(|r| r.canonical_id.as_str())
            .collect::<Vec<_>>();
        if let Some(i) = quote::choice_answer(&db, &pool, &groups, &primary_terms)? {
            scored[..=i].rotate_right(1);
        }
    }
    // Inspect a fixed, page-independent prefix. Keep offsets stable and
    // retain only coordinates, never a second copy of the transcript.
    let mut answers = HashMap::new();
    if keyword_search {
        if let Some(question) = question::Question::parse(&opts.query, speaker)
            .filter(|q| opts.role.is_none_or(|role| role == q.role()))
        {
            for rank in scored.iter().filter(|r| r.tier > 1).take(8) {
                if let Some(evidence) = db
                    .load_winning_source_record(&rank.canonical_id)?
                    .and_then(|rec| question.best(&rec))
                {
                    answers.insert(rank.doc_id, evidence);
                }
            }
            if !answers.is_empty() {
                scored.sort_by_key(|rank| {
                    std::cmp::Reverse(answers.get(&rank.doc_id).map(|e| e.score))
                });
            }
        }
    }
    if let Some(role) = opts.role {
        // A header, tag, discarded copy or opposite speaker cannot fill a role
        // slot. Stop after the requested page and one lookahead for preview.
        let count = offset
            .saturating_add(limit)
            .saturating_add(usize::from(preview));
        let mut accepted = Vec::new();
        for rank in scored {
            if verified.contains_key(&rank.doc_id)
                || db
                    .load_winning_source_record(&rank.canonical_id)?
                    .is_some_and(|rec| !role_matches(&rec, &terms, 1, Some(role)).is_empty())
            {
                accepted.push(rank);
                if accepted.len() == count {
                    break;
                }
            }
        }
        scored = accepted;
    }
    let has_more = scored.len() > offset.saturating_add(pool);
    let mut page = scored
        .into_iter()
        .skip(offset)
        .take(pool)
        .collect::<Vec<_>>();
    let mut sessions = if let Some(rows) = single_batch {
        rows
    } else {
        let ids = page.iter().map(|r| r.doc_id).collect::<Vec<_>>();
        db.load_sessions_by_doc_ids(&ids)?
    };
    if matches!(mode, SearchMode::Context) {
        // Consider a correction just outside a small context limit, without
        // loading extra transcripts or changing the public search ordering.
        page.sort_by_cached_key(|rank| {
            std::cmp::Reverse(
                sessions
                    .get(&rank.doc_id)
                    .and_then(|s| context::latest_update(s, &groups, &raw_low)),
            )
        });
        page.truncate(limit);
    } else if matches!(mode, SearchMode::Decisions(_)) && page.len() > limit {
        // Preserve the strongest lexical matches, then prefer conclusions
        // and corrections over incidental mentions.
        page[limit / 3..].sort_by_cached_key(|rank| {
            let priority = sessions
                .get(&rank.doc_id)
                .map(|s| decisions::priority(s, &groups, &raw_low, range));
            std::cmp::Reverse((rank.symbols, priority))
        });
        // For a question about changes reserve at most one slot for a
        // directly matching implementation. Never add an out-of-scope ID.
        let suffix = &opts.query.trim()[topic.len()..];
        if ["修改", "改动", "实施", "实现", "更新", "修复"]
            .iter()
            .any(|verb| suffix.contains(verb))
        {
            let candidates = page
                .iter()
                .enumerate()
                .filter_map(|(rank, hit)| sessions.get(&hit.doc_id).map(|s| (rank, s)));
            if let Some(i) =
                decisions::implementation_rank(&db, candidates, &groups, &raw_low, range)?
            {
                if i >= limit {
                    page.swap(limit - 1, i);
                }
            }
        } else if suffix.is_empty()
            && groups.len() == 1
            && limit > 1
            && sessions.get(&page[limit - 1].doc_id).is_some_and(|s| {
                decisions::priority(s, &groups, &raw_low, range) == decisions::Priority::Mention
            })
        {
            // A bare topic can have dozens of similar mentions. Spend at
            // most one non-conclusion slot on a directly verified short turn.
            let ids: Vec<_> = page.iter().map(|hit| hit.doc_id).collect();
            if let Some(i) = decisions::short_check_rank(&db, &ids, &sessions, &raw_low, range)? {
                if i >= limit && page[i].symbols >= page[limit - 1].symbols {
                    page.swap(limit - 1, i);
                }
            }
        }
        page.truncate(limit);
    }
    let direct_answer = page
        .first()
        .is_some_and(|r| answers.contains_key(&r.doc_id));
    let mut results = Vec::with_capacity(page.len());
    for rank in page {
        let Some(s) = sessions.remove(&rank.doc_id) else {
            continue;
        };
        // Project reports read the winning source once, in their own evidence
        // pass. Do not scan a long transcript here for an unused snippet.
        if !keyword_search {
            results.push(session_to_hit(
                &bindings,
                s,
                rank.tier,
                rank.score,
                rank.bm25,
                rank.recency,
                rank.cwd,
                Vec::new(),
                String::new(),
                String::new(),
            ));
            continue;
        }
        let source = db.load_winning_source_record(&s.canonical_id)?;
        let answer = answers.get(&rank.doc_id);
        let mut found = source.as_ref().and_then(|rec| {
            if let Some(evidence) = answer {
                return evidence.resolve(rec);
            }
            if let Some(role) = preferred {
                if let Some(hit) = role_matches(rec, &terms, 1, Some(role)).into_iter().next() {
                    if role == Role::Prompt {
                        // Topic extraction strips the question about the new value.
                        return Some(
                            snippet::corrected_value(rec, &hit, &opts.query, &primary_terms)
                                .unwrap_or(hit),
                        );
                    }
                    return Some(hit);
                }
                if opts.role.is_some() {
                    return None;
                }
            }
            // A fragment mentioning "file" or "version" need not be asking
            // for an artifact. Return the message we actually ranked.
            if rank.literal {
                if let Some(hit) = snippet::literal_prompt(rec, &raw_low) {
                    return Some(hit);
                }
                if let Some(pos) = verified.get(&s.doc_id) {
                    return pos.resolve(rec, &raw_low);
                }
                if !raw_low.contains(char::is_whitespace) {
                    if let Some(hit) = text_matches(rec, &terms[..1], 1).into_iter().next() {
                        return Some(hit);
                    }
                }
            }
            let hit = source_matches(rec, &terms, 1).into_iter().next()?;
            Some(snippet::corrected_value(rec, &hit, &raw_low, &primary_terms).unwrap_or(hit))
        });
        if opts.role.is_some() && found.is_none() {
            continue;
        }
        if let Some(m) = &mut found {
            if answer.is_none() {
                m.focus_long_answer(&raw_low, &groups);
            }
        }
        let (field, snippet) = if let Some(m) = &found {
            // A literal preview only needs the surrounding words. Keep full
            // answer windows for questions and explicit detailed lists.
            let snippet = if answer.is_some() {
                m.excerpt(240)
            } else if preview
                && rank.literal
                && preferred.is_none()
                && !raw_low.contains(char::is_whitespace)
                && m.length <= 100
                && m.value().to_lowercase() == raw_low
            {
                m.excerpt(160)
            } else {
                m.snippet(&raw_low, &primary_terms)
            };
            (m.role.to_string(), snippet)
        } else {
            extract_best_snippet(&s, &terms)
        };
        // Include terms present only in the archived body. Build this list only
        // for the returned page, keeping the candidate set small for common words.
        let text = if opts.role.is_some() {
            snippet.to_lowercase()
        } else {
            std::iter::once(&snippet)
                .chain(std::iter::once(&s.title))
                .chain(&s.prompts)
                .chain(&s.tags)
                .chain(s.conclusions.iter().map(|c| &c.text))
                .map(|part| part.to_lowercase())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let matched_terms = primary_terms
            .iter()
            .filter(|term| text.contains(term.as_str()))
            .cloned()
            .chain(
                synonym_terms
                    .iter()
                    .filter(|term| text.contains(term.as_str()))
                    .map(|term| format!("~{term}")),
            )
            .collect();
        let mut hit = session_to_hit(
            &bindings,
            s,
            rank.tier,
            rank.score,
            rank.bm25,
            rank.recency,
            rank.cwd,
            matched_terms,
            field,
            snippet,
        );
        if let Some(role) = opts.role {
            hit.conclusions
                .retain(|c| c.origin.is_some_and(|o| o.role == role));
        }
        if let Some(m) = found {
            hit.also_in_other_role = (literal || preferred.is_some())
                && source
                    .as_ref()
                    .is_some_and(|rec| quote::repeated(rec, &m, &raw_low));
            let location = m.location();
            hit.reference = Some(reference::seal(&hit.canonical_id, &location, m.text));
            hit.match_location = Some(location);
        }
        results.push(hit);
    }

    Ok(SearchPage {
        empty_hint: empty_hint(results.is_empty())?,
        hits: results,
        primary: primary_terms,
        synonyms: synonym_terms,
        concepts: groups,
        direct_answer,
        has_more,
    })
}

fn collect_search_terms(raw_low: &str, primary: &[String], synonyms: &[String]) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let trimmed = raw_low.trim();
    if !trimmed.is_empty() {
        terms.push(trimmed.to_string());
        for piece in trimmed.split_whitespace().take(8) {
            if !piece.is_empty() && !question_filler(piece) && !terms.iter().any(|t| t == piece) {
                terms.push(piece.to_string());
            }
        }
    }
    for x in primary.iter().chain(synonyms.iter()) {
        let low = x.trim().to_lowercase();
        if !low.is_empty() && !terms.iter().any(|t| t == &low) {
            terms.push(low);
        }
    }
    terms
}

struct SourceMatch<'a> {
    role: &'static str,
    index: usize,
    start: usize,
    length: usize,
    text: &'a str,
}

impl SourceMatch<'_> {
    fn value(&self) -> String {
        self.text
            .chars()
            .skip(self.start)
            .take(self.length)
            .collect()
    }

    fn location(&self) -> String {
        format!("{} #{} @ char {}", self.role, self.index, self.start)
    }

    fn excerpt(&self, max_chars: usize) -> String {
        excerpt_at(self.text, self.start, self.length, max_chars)
    }
}

fn excerpt_at(text: &str, position: usize, length: usize, max_chars: usize) -> String {
    let room = max_chars.saturating_sub(length);
    let start = position.saturating_sub(room / 3);
    let mut chars = text.chars().skip(start);
    let body: String = chars.by_ref().take(max_chars).collect();
    let prefix = if start == 0 { "" } else { "..." };
    let suffix = if chars.next().is_some() { "..." } else { "" };
    format!("{prefix}{body}{suffix}")
}

// Positions are Unicode character offsets in the archived message. Case
// folding may expand a character, so a byte index in the folded string is
// not necessarily a valid offset in the original.
fn match_position(text: &str, folded: &str, byte: usize) -> usize {
    if text.is_ascii() {
        return byte;
    }
    let offset = folded[..byte].chars().count();
    if text.chars().count() == folded.chars().count() {
        return offset;
    }
    let mut consumed = 0;
    text.chars()
        .take_while(|c| {
            consumed += c.to_lowercase().count();
            consumed <= offset
        })
        .count()
}

fn source_matches<'a>(
    rec: &'a SourceRecordRow,
    terms: &[String],
    limit: usize,
) -> Vec<SourceMatch<'a>> {
    let mut selected: Vec<_> = requested_artifacts(rec, terms, limit)
        .into_iter()
        .map(|(_, m)| m)
        .collect();
    if selected.len() >= limit {
        return selected;
    }
    let matches = text_matches(rec, terms, limit);
    if selected.is_empty() {
        return matches;
    }
    for m in matches {
        if !selected
            .iter()
            .any(|hit| hit.role == m.role && hit.index == m.index)
        {
            selected.push(m);
            if selected.len() == limit {
                break;
            }
        }
    }
    selected
}

fn text_matches<'a>(
    rec: &'a SourceRecordRow,
    terms: &[String],
    limit: usize,
) -> Vec<SourceMatch<'a>> {
    role_matches(rec, terms, limit, None)
}

fn role_matches<'a>(
    rec: &'a SourceRecordRow,
    terms: &[String],
    limit: usize,
    selected: Option<Role>,
) -> Vec<SourceMatch<'a>> {
    let mut found = Vec::new();
    let mut phases = vec![Phase::Unknown; rec.asst.len()];
    for turn in &rec.timeline {
        if turn.role == Role::Assistant {
            if let Some(phase) = phases.get_mut(turn.index) {
                *phase = turn.phase;
            }
        }
    }
    for (role, messages) in [("prompt", &rec.prompts), ("assistant", &rec.asst)] {
        if selected.is_some_and(|r| r.label() != role) {
            continue;
        }
        for (index, text) in messages.iter().enumerate() {
            let folded = text.to_lowercase();
            let mut count = 0usize;
            let mut best = None;
            let mut first = usize::MAX;
            let mut last = 0;
            for (i, term) in terms.iter().enumerate() {
                if let Some(byte) = folded.find(term) {
                    count += 1;
                    first = first.min(byte);
                    last = last.max(byte);
                    // Prefer the entire literal query over its identifiers and synonyms.
                    let key = (i == 0, term.chars().count(), std::cmp::Reverse(byte));
                    best = Some(best.map_or(key, |current| std::cmp::max(current, key)));
                    if i == 0 {
                        break;
                    }
                }
            }
            if let Some((exact, length, std::cmp::Reverse(byte))) = best {
                let start = match_position(text, &folded, byte);
                // A progress message is a useful fallback, but a completed
                // answer with comparable coverage is better reading material.
                let assistant = role == "assistant";
                let final_answer = assistant && phases[index] == Phase::FinalAnswer;
                let progress = assistant
                    && (phases[index] == Phase::Commentary
                        || text.starts_with("[external_agent_tool_"));
                // A long transcript can mention every keyword in unrelated
                // sections. Allow a focused answer with similar coverage to win.
                if count >= 4 && last - first > 4096 {
                    count -= 2;
                }
                found.push((
                    (
                        exact,
                        !progress,
                        if selected == Some(Role::Prompt) {
                            snippet::prompt_priority(&folded, byte)
                        } else {
                            (false, false)
                        },
                        count + usize::from(final_answer),
                        length,
                        final_answer,
                        if final_answer || selected.is_some() {
                            index
                        } else {
                            0
                        },
                    ),
                    SourceMatch {
                        role,
                        index,
                        start,
                        length,
                        text,
                    },
                ));
            }
        }
    }
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    found.into_iter().take(limit).map(|(_, m)| m).collect()
}

fn requested_artifacts<'a>(
    rec: &'a SourceRecordRow,
    terms: &[String],
    limit: usize,
) -> Vec<(&'static str, SourceMatch<'a>)> {
    let Some(raw) = terms.first() else {
        return Vec::new();
    };
    let kinds = artifacts::requested(raw);
    if kinds.is_empty() {
        return Vec::new();
    }
    artifacts::locate(rec, &kinds, terms, limit)
}

fn centered_excerpt(text: &str, needle: &str, max_chars: usize) -> String {
    let folded = text.to_lowercase();
    let Some(byte) = folded.find(needle) else {
        return clip_str(text, max_chars);
    };
    let start = match_position(text, &folded, byte);
    let length = needle.chars().count();
    excerpt_at(text, start, length, max_chars)
}

fn find_matching_term<'a>(haystack_low: &str, terms: &[&'a str]) -> Option<&'a str> {
    terms
        .iter()
        .copied()
        .find(|t| !t.is_empty() && haystack_low.contains(*t))
}

fn extract_best_snippet(s: &StoredSession, terms: &[String]) -> (String, String) {
    let all_terms: Vec<&str> = terms.iter().map(String::as_str).collect();
    for c in &s.conclusions {
        let low = c.text.to_lowercase();
        if let Some(t) = find_matching_term(&low, &all_terms) {
            return (
                "conclusion".to_string(),
                format!("[{}] {}", c.kind, centered_excerpt(&c.text, t, 220)),
            );
        }
    }
    for p in &s.prompts {
        let low = p.to_lowercase();
        if let Some(t) = find_matching_term(&low, &all_terms) {
            return ("prompt".to_string(), centered_excerpt(p, t, 220));
        }
    }
    for a in &s.asst_tail {
        let low = a.to_lowercase();
        if let Some(t) = find_matching_term(&low, &all_terms) {
            return ("assistant".to_string(), centered_excerpt(a, t, 220));
        }
    }
    let title_low = s.title.to_lowercase();
    if let Some(t) = find_matching_term(&title_low, &all_terms) {
        return ("title".to_string(), centered_excerpt(&s.title, t, 220));
    }
    for art in &s.artifacts {
        let low = art.value.to_lowercase();
        if let Some(t) = find_matching_term(&low, &all_terms) {
            return (
                "artifact".to_string(),
                format!("`{}` {}", art.kind, centered_excerpt(&art.value, t, 200)),
            );
        }
    }
    (
        "fts_body".to_string(),
        format!(
            "（命中索引，可用 `engram show {} --mode full --query <关键词>` 查看详情）",
            reference::display_id(&s.canonical_id)
        ),
    )
}

#[allow(clippy::too_many_arguments)]
fn session_to_hit(
    bindings: &Bindings,
    s: StoredSession,
    tier: u8,
    score: f64,
    bm25: f64,
    recency_boost: f64,
    cwd_boost: f64,
    matched_terms: Vec<String>,
    match_field: String,
    snippet: String,
) -> SearchHit {
    let manual = bindings.get(&s.canonical_id);
    let cwd = Redactor::redact_inplace(manual.unwrap_or(&s.cwd));
    let original_cwd = manual.map(|_| Redactor::redact_inplace(&s.cwd));
    SearchHit {
        tier,
        score,
        bm25,
        recency_boost,
        cwd_boost,
        id: s.id,
        canonical_id: s.canonical_id,
        agent: s.agent,
        title: Redactor::redact_inplace(&s.title),
        cwd,
        original_cwd,
        start: s.start,
        end: s.end,
        msgs: s.msgs,
        tokens: s.tokens,
        tags: s.tags,
        wiki_pages: s.wiki_pages,
        // Old archives can be searched before the first refresh. JSON callers
        // get these fields directly, without a final text-rendering pass.
        conclusions: s
            .conclusions
            .into_iter()
            .take(4)
            .map(|mut c| {
                c.text = Redactor::redact_owned(c.text);
                c
            })
            .collect(),
        match_field,
        also_in_other_role: false,
        snippet: Redactor::redact_inplace(&snippet),
        match_location: None,
        reference: None,
        raw_path: s.raw_md_path,
        matched_terms,
    }
}

pub fn show_session(
    kb_root: &Path,
    session_id: &str,
    mode: &str,
    max_tokens: usize,
) -> Result<Option<String>> {
    show_session_with_query(kb_root, session_id, mode, None, max_tokens)
}

pub fn show_session_with_query(
    kb_root: &Path,
    session_id: &str,
    mode: &str,
    query: Option<&str>,
    max_tokens: usize,
) -> Result<Option<String>> {
    show_session_configured(
        &Config::default(),
        kb_root,
        session_id,
        mode,
        query,
        max_tokens,
    )
}

pub fn show_session_configured(
    cfg: &Config,
    kb_root: &Path,
    session_id: &str,
    mode: &str,
    query: Option<&str>,
    max_tokens: usize,
) -> Result<Option<String>> {
    let _read_lock = KbReadLock::acquire(kb_root)?;
    let db = Database::open_readonly(kb_root)?;
    db.ensure_consistent_for_read(kb_root)?;
    let Some(s) = reference::lookup(&db, session_id)? else {
        return Ok(None);
    };

    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", s.title));
    out.push_str(&format!(
        "- **ID**: `{}` (`{}`) ｜ **Client**: `{}` ｜ **Time**: {} ｜ **Msgs**: {} ｜ **Raw Tokens**: {}\n",
        Redactor::redact_inplace(&s.id),
        reference::display_id(&s.canonical_id),
        s.agent,
        format_ymdhms(s.end),
        s.msgs,
        s.tokens
    ));
    let bindings = Bindings::load(&db)?;
    let manual = bindings.get(&s.canonical_id);
    if let Some(cwd) = manual {
        let cwd = if cwd.is_empty() { "通用对话" } else { cwd };
        out.push_str(&format!("- **Workspace**: `{cwd}`（手动指定）\n"));
        let original = if s.cwd.is_empty() {
            "未记录"
        } else {
            &s.cwd
        };
        out.push_str(&format!("- **原始目录**: `{original}`\n"));
    } else if !s.cwd.is_empty() {
        out.push_str(&format!("- **Workspace**: `{}`\n", s.cwd));
    }
    if !s.tags.is_empty() {
        out.push_str(&format!("- **Topics**: {}\n", s.tags.join(", ")));
    }
    if !s.wiki_pages.is_empty() {
        out.push_str(&format!("- **Wiki Pages**: {}\n", s.wiki_pages.join(", ")));
    }
    out.push('\n');

    match mode {
        "conclusions" => {
            out.push_str("## 结论与踩坑（待核实线索）\n\n");
            if s.conclusions.is_empty() {
                out.push_str("- （未抽取到显式标记结论，可用 `--mode summary` 查看原请求）\n");
            } else {
                for c in &s.conclusions {
                    let origin = c
                        .origin
                        .map(|turn| format!(" · {} #{}", turn.label(), turn.index))
                        .unwrap_or_default();
                    out.push_str(&format!("- [{}{}] {}\n", c.kind, origin, c.text));
                }
            }
            if !s.artifacts.is_empty() {
                out.push_str("\n## 历史产物与命令\n\n");
                for a in &s.artifacts {
                    out.push_str(&format!("- `{}` `{}`\n", a.kind, a.value));
                }
            }
        }
        "timeline" => {
            if let Some(rec) = db.load_winning_source_record(&s.canonical_id)? {
                let body = context::timeline(cfg, &rec, &s, query, max_tokens);
                let project = manual
                    .map(|cwd| {
                        if cwd.is_empty() {
                            " · 通用对话（手动指定）".into()
                        } else {
                            format!(" · 手动归属 `{cwd}`")
                        }
                    })
                    .unwrap_or_default();
                out = format!(
                    "{}{project}\n{body}",
                    reference::display_id(&s.canonical_id)
                );
            } else {
                out.push_str("缺少消息来源，无法恢复时间顺序。\n");
            }
        }
        "full" => {
            if let Some(rec) = db.load_winning_source_record(&s.canonical_id)? {
                if let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) {
                    let tokenizer = Tokenizer::new(&cfg.domain_words, &cfg.synonyms);
                    let expanded = tokenizer.expand_query(q);
                    let terms = collect_search_terms(
                        &expanded.raw.to_lowercase(),
                        &expanded.primary_terms,
                        &expanded.synonym_terms,
                    );
                    let matches = source_matches(&rec, &terms, 8);
                    let mut focus = String::new();
                    if matches.is_empty() {
                        focus.push_str("未在已归档正文中找到匹配段落。\n\n");
                    } else {
                        for m in matches {
                            let excerpt = m.excerpt(
                                max_tokens.saturating_sub(48).max(m.length).clamp(16, 600),
                            );
                            focus.push_str(&format!("**[{}]**\n{excerpt}\n\n", m.location()));
                        }
                    }
                    // Put the located text before metadata so a long title or
                    // workspace path cannot crowd it out of a small budget.
                    out.insert_str(0, &focus);
                }
                out.push_str("## 已归档正文（按角色分组）\n\n");
                for (i, p) in rec.prompts.iter().enumerate() {
                    out.push_str(&format!("### prompt #{i}\n\n{p}\n\n"));
                }
                for (i, a) in rec.asst.iter().enumerate() {
                    out.push_str(&format!("### assistant #{i}\n\n{a}\n\n"));
                }
            } else {
                let raw_full = kb_root.join(&s.raw_md_path);
                if raw_full.is_file() {
                    let text = fs::read_to_string(&raw_full)?;
                    if manual.is_some() {
                        out.push_str(&text);
                    } else {
                        out = text;
                    }
                } else {
                    append_summary_sections(&mut out, &s, true);
                }
            }
        }
        _ => {
            append_summary_sections(&mut out, &s, false);
        }
    }

    // Defense-in-depth in-place redaction across ALL modes before returning to agent context!
    let safe_out = Redactor::redact_inplace(&out);
    Ok(Some(enforce_token_budget(&safe_out, max_tokens)))
}

fn append_summary_sections(out: &mut String, s: &StoredSession, include_asst: bool) {
    if !s.conclusions.is_empty() {
        out.push_str("## 关键结论与踩坑（待核实线索）\n\n");
        for c in &s.conclusions {
            out.push_str(&format!("- [{}] {}\n", c.kind, c.text));
        }
        out.push('\n');
    }
    if !s.artifacts.is_empty() {
        out.push_str("## 历史产物与命令\n\n");
        for a in &s.artifacts {
            out.push_str(&format!("- `{}` `{}`\n", a.kind, a.value));
        }
        out.push('\n');
    }
    if !s.prompts.is_empty() {
        out.push_str(&format!("## 用户请求（采样 {} 条）\n\n", s.prompts.len()));
        for (i, p) in s.prompts.iter().enumerate() {
            out.push_str(&format!("{}. {}\n", i + 1, clip_str(p, 320)));
        }
        out.push('\n');
    }
    if include_asst && !s.asst_tail.is_empty() {
        out.push_str("## 末段助手摘录\n\n");
        for a in &s.asst_tail {
            out.push_str(&format!("{}\n\n---\n\n", clip_str(a, 1000)));
        }
    }
}

pub fn read_topic_page(
    kb_root: &Path,
    topic_query: &str,
    filter_query: Option<&str>,
    force_full: bool,
    max_tokens: usize,
) -> Result<Option<(TopicPageMeta, String)>> {
    if topic_query.trim().is_empty() {
        return Ok(None);
    }
    let _read_lock = KbReadLock::acquire(kb_root)?;
    let db = Database::open_readonly(kb_root)?;
    db.ensure_consistent_for_read(kb_root)?;
    let Some(meta) = db.find_topic(topic_query)? else {
        return Ok(None);
    };
    let full_path = kb_root.join(&meta.file_path);
    let content = fs::read_to_string(&full_path)?;

    let filter_query = filter_query.filter(|q| !q.trim().is_empty());
    let body = if force_full || (meta.read_hint == "page" && filter_query.is_none()) {
        content
    } else if let Some(fq) = filter_query {
        let terms: Vec<String> = fq
            .split_whitespace()
            .map(|w| w.to_lowercase())
            .filter(|w| !w.is_empty())
            .collect();
        let mut matched = vec![format!(
            "# {} (read_hint: `{}`)\n",
            meta.title, meta.read_hint
        )];
        // Count only visible body lines. Metadata and section headings
        // must not suppress the second (any-term) pass.
        let body = content
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---\n").map(|(_, body)| body))
            .unwrap_or(&content);
        for require_all in [true, false] {
            let mut heading = None;
            for line in body.lines() {
                if line.starts_with('#') {
                    heading = line.starts_with("## ").then_some(line);
                    continue;
                }
                let low = line.to_lowercase();
                let Some(term) = terms.iter().find(|t| low.contains(t.as_str())) else {
                    continue;
                };
                if require_all && !terms.iter().all(|t| low.contains(t.as_str())) {
                    continue;
                }
                if let Some(h) = heading.take() {
                    matched.push(clip_str(h, 400));
                }
                matched.push(centered_excerpt(line, term, 400));
            }
            if matched.len() > 1 || terms.len() == 1 {
                break;
            }
        }
        if matched.len() == 1 {
            matched.push("未找到匹配的正文。".to_string());
        }
        matched.join("\n")
    } else {
        let mut preview = format!(
            "# {} (read_hint: `{}`, {} tokens covering {} raw tokens across {} sessions)\n\n",
            meta.title,
            meta.read_hint,
            meta.payload_tokens,
            meta.covered_tokens,
            meta.sessions.len()
        );
        preview.push_str("> 提示：本页标注为 `grep`/`either`，为省 token 未整页展开。请传入 `filter_query` 过滤或使用 `engram search` / `engram show <id>` 精准读取，或显式传 `force_full=true`。\n\n");
        for line in content.lines().take(35) {
            preview.push_str(&clip_str(line, 240));
            preview.push('\n');
        }
        preview
    };

    let safe_body = Redactor::redact_inplace(&body);
    Ok(Some((meta, enforce_token_budget(&safe_body, max_tokens))))
}

/// Keep the estimated cost of the text and any truncation notice within the budget.
pub fn enforce_token_budget(text: &str, max_tokens: usize) -> String {
    budgeted_text(text, max_tokens).0
}

// Return the original byte range retained, excluding the truncation notice.
fn budgeted_text(text: &str, max_tokens: usize) -> (String, usize) {
    if max_tokens == 0 {
        return (String::new(), 0);
    }
    let prefix = budget_prefix(text, max_tokens);
    if prefix.len() == text.len() {
        return (text.to_owned(), text.len());
    }
    let notice = format!("\n... [truncated to ~{max_tokens} token budget]\n");
    let cost = est_tokens(&notice);
    if max_tokens <= cost * 2 {
        return (prefix.to_owned(), prefix.len());
    }
    let kept = budget_prefix(prefix, max_tokens - cost);
    (format!("{kept}{notice}"), kept.len())
}

pub fn format_search_report(
    hits: &[SearchHit],
    primary: &[String],
    synonyms: &[String],
    elapsed_ms: u128,
) -> String {
    if hits.is_empty() {
        return format!(
            "未命中（{} ms）。可放宽关键词、去掉 --since 过滤，或检查是否已运行 `engram build`。\n",
            elapsed_ms
        );
    }
    let mut out = format!(
        "命中 {} 个会话（{} ms）｜主词：{}",
        hits.len(),
        elapsed_ms,
        if primary.is_empty() {
            "（按时间倒序）".to_string()
        } else {
            primary.join("、")
        }
    );
    if !synonyms.is_empty() {
        out.push_str(&format!("｜同义扩展：{}", synonyms.join("、")));
    }
    out.push_str("\n\n");

    for (i, h) in hits.iter().enumerate() {
        let tier_label = match h.tier {
            3 => "T3:FTS",
            2 => "T2:SYN",
            1 => "T1:SUB",
            _ => "RECENT",
        };
        out.push_str(&format!(
            "{}. [{tier_label} | score {:.4}] {} (`{}`)\n",
            i + 1,
            h.score,
            h.title,
            h.agent
        ));
        out.push_str(&format!(
            "   {} ｜ {} msgs ｜ ~{} tok ｜ id=`{}`\n",
            format_ymdhms(h.end),
            h.msgs,
            h.tokens,
            reference::display_id(&h.canonical_id)
        ));
        if h.cwd.is_empty() && h.original_cwd.is_some() {
            out.push_str("   通用对话（手动指定）\n");
        } else if !h.cwd.is_empty() {
            let note = if h.original_cwd.is_some() {
                "（手动指定）"
            } else {
                ""
            };
            out.push_str(&format!("   cwd: {}{note}\n", h.cwd));
        }
        if !h.tags.is_empty() {
            out.push_str(&format!("   topics: {}\n", h.tags.join(", ")));
        }
        if !h.matched_terms.is_empty() {
            out.push_str(&format!("   matched: {}\n", h.matched_terms.join(", ")));
        }
        if let Some(loc) = h.reference.as_ref().or(h.match_location.as_ref()) {
            out.push_str(&format!("   location: {loc}\n"));
        }
        if h.also_in_other_role {
            out.push_str("   用户和助手均提到该原文。\n");
        }
        if !h.snippet.is_empty() {
            out.push_str(&format!("   [{}] > {}\n", h.match_field, h.snippet));
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "使用 `engram show <id> --at '<location>'` 回查原文，或用 `--mode conclusions` 查看结论。（{}）\n",
        now_str()
    ));
    out
}
