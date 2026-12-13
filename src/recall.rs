use crate::builder::{
    format_ymdhms, has_changes_in_sources, now_str, run_build, BuildOptions, KbReadLock,
};
use crate::config::Config;
use crate::db::{clip_str, Database, SourceRecordRow, StoredSession};
use crate::extract::{budget_prefix, est_tokens};
use crate::model::{GateState, SearchHit, TopicPageMeta};
use crate::redact::Redactor;
use crate::tokenizer::Tokenizer;
use anyhow::{bail, Result};
use chrono::{Local, NaiveDate, TimeZone, Utc};
use rusqlite::types::Value as SqlValue;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct SearchOptions {
    pub query: String,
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
    match KbReadLock::acquire(kb_root) {
        Ok(_lock) => check_gate_locked(kb_root, force_gate),
        Err(e) => GateCheck::Corrupt(e.to_string()),
    }
}

fn check_gate_locked(kb_root: &Path, force_gate: bool) -> GateCheck {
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
    if let Err(e) =
        Database::open_readonly(kb_root).and_then(|db| db.ensure_consistent_for_read(kb_root))
    {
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
    let lock = KbReadLock::acquire(kb_root)?;
    let initial = check_gate_locked(kb_root, force_gate);
    if !matches!(initial, GateCheck::Dormant(_)) || *refresh_count != 0 {
        return Ok((initial, lock));
    }
    let discovery = crate::adapters::discover_with_report(&cfg.sources, !cfg.sources_only);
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
    let lock = KbReadLock::acquire(kb_root)?;
    Ok((check_gate_locked(kb_root, force_gate), lock))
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

/// Build SQL filter clauses applied BEFORE `ORDER BY` and `LIMIT`!
/// - `--cwd`: path-segment-bounded match (prevents `proj` matching `project-b` and handles trailing `/`)
/// - `--tag`: exact element match via SQLite `json_each` (prevents `go` matching `golang` or `"` matching all)
fn build_filter_clauses(
    since_ts: Option<f64>,
    agent: &Option<String>,
    cwd: &Option<String>,
    tag: &Option<String>,
    params_out: &mut Vec<SqlValue>,
) -> Vec<String> {
    let mut clauses = Vec::new();
    if let Some(st) = since_ts {
        params_out.push(SqlValue::Real(st));
        clauses.push(format!("s.end_ts >= ?{}", params_out.len()));
    }
    if let Some(ref a) = agent {
        let trimmed = a.trim().to_ascii_lowercase();
        if !trimmed.is_empty() {
            params_out.push(SqlValue::Text(trimmed));
            clauses.push(format!("lower(s.agent) = ?{}", params_out.len()));
        }
    }
    if let Some(ref c) = cwd {
        let norm = c.trim().replace('\\', "/").trim_matches('/').to_lowercase();
        if !norm.is_empty() {
            let needle = format!("/{norm}/");
            params_out.push(SqlValue::Text(needle));
            clauses.push(format!(
                "instr('/' || trim(lower(replace(s.cwd, '\\', '/')), '/') || '/', ?{}) > 0",
                params_out.len()
            ));
        }
    }
    if let Some(ref t) = tag {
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
    fts_query: &str,
    since_ts: Option<f64>,
    opts: &SearchOptions,
) -> Result<HashMap<i64, f64>> {
    let mut values = vec![SqlValue::Text(fts_query.to_string())];
    let filters = build_filter_clauses(since_ts, &opts.agent, &opts.cwd, &opts.tag, &mut values);
    let filter_sql = filters
        .iter()
        .map(|f| format!(" AND {f}"))
        .collect::<String>();
    let sql = format!(
        "SELECT s.doc_id, -bm25(sessions_fts, 10.0, 8.0, 5.0, 6.0, 4.0, 1.5)
         FROM sessions_fts
         LEFT JOIN session_chunks c ON c.chunk_id = -sessions_fts.rowid
         JOIN sessions s ON s.doc_id = COALESCE(c.doc_id, sessions_fts.rowid)
         WHERE sessions_fts MATCH ?1{filter_sql}"
    );
    let mut stmt = db.conn.prepare(&sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(&values))?;
    let mut scores = HashMap::<i64, f64>::new();
    while let Some(row) = rows.next()? {
        let score = row.get::<_, f64>(1)?;
        let best = scores.entry(row.get(0)?).or_default();
        *best = (*best).max(score);
    }
    Ok(scores)
}

/// Use the same winning source as full mode. A discarded copy must never
/// produce a result that the user cannot open.
fn run_substring_fallback_candidates(
    db: &Database,
    raw_low: &str,
    since_ts: Option<f64>,
    opts: &SearchOptions,
    scan_source_records: bool,
) -> Result<Vec<i64>> {
    let mut values = Vec::new();
    let mut terms = Vec::new();
    for piece in raw_low
        .split(|c: char| c.is_whitespace() || ",，、;；".contains(c))
        .filter(|s| !s.is_empty())
        .take(6)
    {
        values.push(SqlValue::Text(piece.to_string()));
        let idx = values.len();
        let mut clause = format!(
            "instr(lower(s.title), ?{idx}) > 0 OR instr(lower(s.prompts_json), ?{idx}) > 0
             OR instr(lower(s.conclusions_json), ?{idx}) > 0 OR instr(lower(s.artifacts_json), ?{idx}) > 0
             OR instr(lower(s.asst_tail_json), ?{idx}) > 0"
        );
        if scan_source_records {
            clause.push_str(&format!(
                " OR EXISTS (SELECT 1 FROM source_records sr
                 WHERE sr.canonical_id = s.canonical_id AND sr.source_path = s.source_path
                 AND (instr(lower(sr.prompts_json), ?{idx}) > 0 OR instr(lower(sr.asst_json), ?{idx}) > 0))"
            ));
        }
        terms.push(clause);
    }
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let mut clauses =
        build_filter_clauses(since_ts, &opts.agent, &opts.cwd, &opts.tag, &mut values);
    clauses.push(format!("({})", terms.join(" OR ")));
    let sql = format!(
        "SELECT s.doc_id FROM sessions s WHERE {}",
        clauses.join(" AND ")
    );
    let mut stmt = db.conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(&values), |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn run_search(
    cfg: &Config,
    kb_root: &Path,
    opts: &SearchOptions,
) -> Result<(Vec<SearchHit>, Vec<String>, Vec<String>)> {
    let since_ts = parse_since_strict(opts.since.as_deref())?;
    let _read_lock = KbReadLock::acquire(kb_root)?;
    let db = Database::open_readonly(kb_root)?;
    db.ensure_consistent_for_read(kb_root)?;
    let limit = opts.limit.clamp(1, 100);
    let offset = opts.offset;
    let offset_sql = i64::try_from(offset).map_err(|_| anyhow::anyhow!("offset is too large"))?;

    // Empty query -> direct filtered SQL pagination with LIMIT + OFFSET (never loads entire DB!)
    if opts.query.trim().is_empty() {
        let mut bind_vals: Vec<SqlValue> = Vec::new();
        let where_parts =
            build_filter_clauses(since_ts, &opts.agent, &opts.cwd, &opts.tag, &mut bind_vals);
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
            "SELECT s.doc_id FROM sessions s {where_sql} ORDER BY s.end_ts DESC, s.canonical_id ASC LIMIT ?{lim_idx} OFFSET ?{off_idx}"
        );
        let mut stmt = db.conn.prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::ToSql> = bind_vals
            .iter()
            .map(|v| v as &dyn rusqlite::ToSql)
            .collect();
        let mut doc_ids = Vec::new();
        for r in stmt.query_map(refs.as_slice(), |row| row.get::<_, i64>(0))? {
            doc_ids.push(r?);
        }
        let map = db.load_sessions_by_doc_ids(&doc_ids)?;
        let hits: Vec<SearchHit> = doc_ids
            .into_iter()
            .filter_map(|id| map.get(&id).cloned())
            .map(|s| {
                let snip = s
                    .conclusions
                    .first()
                    .map(|c| format!("[{}] {}", c.kind, clip_str(&c.text, 200)))
                    .or_else(|| s.prompts.first().map(|p| clip_str(p, 200)))
                    .unwrap_or_default();
                session_to_hit(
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
        return Ok((hits, Vec::new(), Vec::new()));
    }

    let tokenizer = Tokenizer::new(&cfg.domain_words, &cfg.synonyms);
    // Tie recency to the archive so the same two pages cannot drift between requests.
    let ref_ts = db.max_session_end_ts()?.max(1.0);
    let expanded = tokenizer.expand_query(&opts.query);
    let primary_terms = expanded.primary_terms;
    let synonym_terms = if opts.use_synonyms {
        expanded.synonym_terms
    } else {
        Vec::new()
    };

    // Strict 3-tier candidate map: doc_id -> (tier: 3=primary FTS, 2=synonym FTS, 1=substring, raw_bm25)
    // Score the same set before slicing pages, including offsets beyond the first 1000 matches.
    let mut cand_map: HashMap<i64, (u8, f64)> = HashMap::new();

    // Tier 3: Primary FTS5 BM25
    if let Some(fts_q) = build_fts_or_query(&primary_terms) {
        for (doc_id, bm) in run_fts_candidates(&db, &fts_q, since_ts, opts)? {
            let positive_bm = bm.max(0.0);
            cand_map.insert(doc_id, (3, positive_bm));
        }
    }

    // Tier 2: Synonym expansion FTS5 BM25
    if !synonym_terms.is_empty() {
        if let Some(syn_q) = build_fts_or_query(&synonym_terms) {
            for (doc_id, bm) in run_fts_candidates(&db, &syn_q, since_ts, opts)? {
                let positive_bm = bm.max(0.0);
                cand_map
                    .entry(doc_id)
                    .and_modify(|e| {
                        e.1 += positive_bm * 0.20;
                    })
                    .or_insert((2, positive_bm));
            }
        }
    }

    // A lower tier can only appear after every FTS hit. Avoid scanning
    // text if this page can be filled by the primary and synonym tiers.
    let raw_low = expanded.raw.to_lowercase();
    if cand_map.len() < offset.saturating_add(limit) {
        for doc_id in
            run_substring_fallback_candidates(&db, &raw_low, since_ts, opts, cand_map.is_empty())?
        {
            cand_map.entry(doc_id).or_insert((1, 1.0));
        }
    }

    let doc_ids: Vec<i64> = cand_map.keys().copied().collect();
    let cwd_norm = opts
        .cwd
        .as_ref()
        .map(|c| c.trim().replace('\\', "/").trim_matches('/').to_lowercase())
        .filter(|s| !s.is_empty());

    // Keep only scores in memory across the full set. Defer source reads,
    // excerpt selection and output redaction until the page is known.
    struct Ranked {
        doc_id: i64,
        canonical_id: String,
        end: f64,
        tier: u8,
        score: f64,
        bm25: f64,
        recency: f64,
        cwd: f64,
    }
    let mut scored = Vec::with_capacity(cand_map.len());
    for batch in doc_ids.chunks(256) {
        for s in db.load_sessions_by_doc_ids(batch)?.into_values() {
            let (tier, raw_bm25) = cand_map[&s.doc_id];
            let title_low = s.title.to_lowercase();
            let prompts_low = s.prompts.join("\n").to_lowercase();
            let concl_low = s
                .conclusions
                .iter()
                .map(|c| c.text.to_lowercase())
                .collect::<Vec<_>>()
                .join("\n");
            let tags_low = s.tags.join(" ").to_lowercase();
            let mut bonus = 1.0;
            if title_low.contains(&raw_low) {
                bonus += 0.60;
            } else if prompts_low.contains(&raw_low) || concl_low.contains(&raw_low) {
                bonus += 0.25;
            }
            if !primary_terms.is_empty()
                && primary_terms.iter().all(|t| {
                    [&title_low, &prompts_low, &concl_low, &tags_low]
                        .iter()
                        .any(|field| field.contains(t.as_str()))
                })
            {
                bonus += 0.35;
            }

            let cwd_boost = match &cwd_norm {
                Some(target) => {
                    let s_cwd = s.cwd.replace('\\', "/").trim_matches('/').to_lowercase();
                    if s_cwd == *target {
                        1.15
                    } else {
                        1.0
                    }
                }
                None => 1.0,
            };

            let age_days = ((ref_ts - s.end).max(0.0)) / 86400.0;
            let recency_boost = 1.0 + 0.35 * (-age_days / 90.0).exp();

            scored.push(Ranked {
                doc_id: s.doc_id,
                canonical_id: s.canonical_id,
                end: s.end,
                tier,
                score: raw_bm25 * bonus * recency_boost * cwd_boost,
                bm25: raw_bm25,
                recency: (recency_boost * 100.0).round() / 100.0,
                cwd: cwd_boost,
            });
        }
    }
    scored.sort_unstable_by(|a, b| {
        b.tier
            .cmp(&a.tier)
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| b.end.total_cmp(&a.end))
            .then_with(|| a.canonical_id.cmp(&b.canonical_id))
    });

    let page = scored
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>();
    let ids = page.iter().map(|r| r.doc_id).collect::<Vec<_>>();
    let mut sessions = db.load_sessions_by_doc_ids(&ids)?;
    let terms = collect_search_terms(&raw_low, &primary_terms, &synonym_terms);
    let mut results = Vec::with_capacity(page.len());
    for rank in page {
        let Some(s) = sessions.remove(&rank.doc_id) else {
            continue;
        };
        let source = db.load_winning_source_record(&s.canonical_id)?;
        let found = source
            .as_ref()
            .and_then(|rec| source_matches(rec, &terms, 1).into_iter().next());
        let (field, snippet) = if let Some(m) = &found {
            (m.role.to_string(), m.excerpt(240))
        } else {
            extract_best_snippet(&s, &terms)
        };
        // Include terms present only in the archived body. Build this list only
        // for the returned page, keeping the candidate set small for common words.
        let text = std::iter::once(&snippet)
            .chain(std::iter::once(&s.title))
            .chain(&s.prompts)
            .chain(&s.tags)
            .chain(s.conclusions.iter().map(|c| &c.text))
            .map(|part| part.to_lowercase())
            .collect::<Vec<_>>()
            .join("\n");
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
        hit.match_location = found.map(|m| m.location());
        results.push(hit);
    }

    Ok((results, primary_terms, synonym_terms))
}

fn collect_search_terms(raw_low: &str, primary: &[String], synonyms: &[String]) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    let trimmed = raw_low.trim();
    if !trimmed.is_empty() {
        terms.push(trimmed.to_string());
        for piece in trimmed.split_whitespace().take(8) {
            if !piece.is_empty() && !terms.iter().any(|t| t == piece) {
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
    let mut found = Vec::new();
    for (role, messages) in [("prompt", &rec.prompts), ("assistant", &rec.asst)] {
        for (index, text) in messages.iter().enumerate() {
            let folded = text.to_lowercase();
            let mut count = 0;
            let mut best = None;
            for (i, term) in terms.iter().enumerate() {
                if let Some(byte) = folded.find(term) {
                    count += 1;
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
                found.push((
                    (exact, count, length),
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
            s.canonical_id
        ),
    )
}

#[allow(clippy::too_many_arguments)]
fn session_to_hit(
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
        cwd: Redactor::redact_inplace(&s.cwd),
        start: s.start,
        end: s.end,
        msgs: s.msgs,
        tokens: s.tokens,
        tags: s.tags,
        wiki_pages: s.wiki_pages,
        conclusions: s.conclusions.into_iter().take(4).collect(),
        match_field,
        snippet: Redactor::redact_inplace(&snippet),
        match_location: None,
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
    let Some(s) = db.get_session_by_id_or_prefix(session_id)? else {
        return Ok(None);
    };

    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", s.title));
    out.push_str(&format!(
        "- **ID**: `{}` (`{}`) ｜ **Client**: `{}` ｜ **Time**: {} ｜ **Msgs**: {} ｜ **Raw Tokens**: {}\n",
        s.id,
        s.canonical_id,
        s.agent,
        format_ymdhms(s.end),
        s.msgs,
        s.tokens
    ));
    if !s.cwd.is_empty() {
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
                    out.push_str(&format!("- [{}] {}\n", c.kind, c.text));
                }
            }
            if !s.artifacts.is_empty() {
                out.push_str("\n## 历史产物与命令\n\n");
                for a in &s.artifacts {
                    out.push_str(&format!("- `{}` `{}`\n", a.kind, a.value));
                }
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
                    out = text;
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
    if max_tokens == 0 {
        return String::new();
    }
    let prefix = budget_prefix(text, max_tokens);
    if prefix.len() == text.len() {
        return text.to_string();
    }
    let notice = format!("\n... [truncated to ~{max_tokens} token budget]\n");
    let cost = est_tokens(&notice);
    if max_tokens <= cost * 2 {
        return prefix.to_string();
    }
    format!("{}{notice}", budget_prefix(prefix, max_tokens - cost))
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
            h.canonical_id
        ));
        if !h.cwd.is_empty() {
            out.push_str(&format!("   cwd: {}\n", h.cwd));
        }
        if !h.tags.is_empty() {
            out.push_str(&format!("   topics: {}\n", h.tags.join(", ")));
        }
        if !h.matched_terms.is_empty() {
            out.push_str(&format!("   matched: {}\n", h.matched_terms.join(", ")));
        }
        if let Some(ref loc) = h.match_location {
            out.push_str(&format!("   location: {loc}\n"));
        }
        if !h.snippet.is_empty() {
            out.push_str(&format!("   [{}] > {}\n", h.match_field, h.snippet));
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "提示：使用 `engram show <id> --mode conclusions` 查看完整结论，或 `--mode full --query <关键词>` 定位已归档正文。（{}）\n",
        now_str()
    ));
    out
}
