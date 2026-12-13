use crate::builder::{format_ymdhms, now_str, KbReadLock};
use crate::config::Config;
use crate::db::{clip_str, Database, StoredSession};
use crate::extract::est_tokens;
use crate::model::{GateState, SearchHit, TopicPageMeta};
use crate::redact::Redactor;
use crate::tokenizer::Tokenizer;
use anyhow::{bail, Result};
use chrono::{Local, NaiveDate, TimeZone, Utc};
use rusqlite::types::Value as SqlValue;
use std::collections::{HashMap, HashSet};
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
}

pub fn check_gate(kb_root: &Path, force_gate: bool) -> GateCheck {
    if force_gate {
        return GateCheck::Allowed;
    }
    let gate_path = kb_root.join("_system").join("gate.json");
    let Ok(text) = fs::read_to_string(&gate_path) else {
        return GateCheck::Allowed;
    };
    let Ok(gate) = serde_json::from_str::<GateState>(&text) else {
        return GateCheck::Allowed;
    };
    if gate.status == "dormant" {
        return GateCheck::Dormant(gate.reason);
    }
    GateCheck::Allowed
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

fn run_fts_candidates(
    db: &Database,
    fts_query: &str,
    since_ts: Option<f64>,
    opts: &SearchOptions,
    max_candidates: usize,
) -> Result<Vec<(i64, f64)>> {
    let mut bind_vals: Vec<SqlValue> = vec![SqlValue::Text(fts_query.to_string())];
    let mut where_parts = vec!["sessions_fts MATCH ?1".to_string()];
    where_parts.extend(build_filter_clauses(
        since_ts,
        &opts.agent,
        &opts.cwd,
        &opts.tag,
        &mut bind_vals,
    ));
    bind_vals.push(SqlValue::Integer(max_candidates as i64));
    let lim_idx = bind_vals.len();

    let sql = format!(
        "SELECT s.doc_id, -bm25(sessions_fts, 10.0, 8.0, 5.0, 6.0, 4.0, 1.5) AS rank
         FROM sessions_fts
         JOIN sessions s ON s.doc_id = sessions_fts.rowid
         WHERE {}
         ORDER BY rank DESC, s.end_ts DESC
         LIMIT ?{lim_idx}",
        where_parts.join(" AND ")
    );

    let mut stmt = db.conn.prepare(&sql)?;
    let refs: Vec<&dyn rusqlite::ToSql> = bind_vals
        .iter()
        .map(|v| v as &dyn rusqlite::ToSql)
        .collect();
    let rows = stmt.query_map(refs.as_slice(), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Multi-piece SQL substring fallback: tries AND of all pieces first, then OR of pieces,
/// searching title, prompts, conclusions, artifacts, AND `asst_tail_json`!
fn run_substring_fallback_candidates(
    db: &Database,
    raw_low: &str,
    since_ts: Option<f64>,
    opts: &SearchOptions,
    exclude: &HashSet<i64>,
    need: usize,
) -> Result<Vec<i64>> {
    if raw_low.is_empty() || need == 0 {
        return Ok(Vec::new());
    }
    let mut pieces: Vec<String> = raw_low
        .split(|c: char| c.is_whitespace() || ",，、;；".contains(c))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(6)
        .collect();
    if pieces.is_empty() {
        pieces.push(raw_low.to_string());
    }

    let mut out = Vec::new();
    let mut seen: HashSet<i64> = exclude.clone();

    for require_all in [true, false] {
        if out.len() >= need || (!require_all && pieces.len() <= 1) {
            break;
        }
        let mut bind_vals: Vec<SqlValue> = Vec::new();
        let mut piece_exprs: Vec<String> = Vec::new();
        for p in &pieces {
            bind_vals.push(SqlValue::Text(p.clone()));
            let idx = bind_vals.len();
            piece_exprs.push(format!(
                "(instr(lower(s.title), ?{idx}) > 0 OR instr(lower(s.prompts_json), ?{idx}) > 0 OR instr(lower(s.conclusions_json), ?{idx}) > 0 OR instr(lower(s.artifacts_json), ?{idx}) > 0 OR instr(lower(s.asst_tail_json), ?{idx}) > 0)"
            ));
        }
        let joiner = if require_all { " AND " } else { " OR " };
        let mut where_parts = vec![format!("({})", piece_exprs.join(joiner))];
        where_parts.extend(build_filter_clauses(
            since_ts,
            &opts.agent,
            &opts.cwd,
            &opts.tag,
            &mut bind_vals,
        ));
        let rem = need - out.len();
        bind_vals.push(SqlValue::Integer((rem + seen.len() + 10) as i64));
        let lim_idx = bind_vals.len();

        let sql = format!(
            "SELECT s.doc_id FROM sessions s WHERE {} ORDER BY s.end_ts DESC LIMIT ?{lim_idx}",
            where_parts.join(" AND ")
        );
        let mut stmt = db.conn.prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::ToSql> = bind_vals
            .iter()
            .map(|v| v as &dyn rusqlite::ToSql)
            .collect();
        let rows = stmt.query_map(refs.as_slice(), |r| r.get::<_, i64>(0))?;
        for row in rows {
            let doc_id = row?;
            if seen.insert(doc_id) {
                out.push(doc_id);
                if out.len() >= need {
                    break;
                }
            }
        }
    }
    Ok(out)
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
    let tokenizer = Tokenizer::new(&cfg.domain_words, &cfg.synonyms);
    let now_ts = Utc::now().timestamp() as f64;
    let limit = opts.limit.clamp(1, 100);
    let offset = opts.offset;

    // Empty query -> direct filtered SQL pagination with LIMIT + OFFSET (never loads entire DB!)
    if opts.query.trim().is_empty() {
        let mut bind_vals: Vec<SqlValue> = Vec::new();
        let where_parts =
            build_filter_clauses(since_ts, &opts.agent, &opts.cwd, &opts.tag, &mut bind_vals);
        bind_vals.push(SqlValue::Integer(limit as i64));
        let lim_idx = bind_vals.len();
        bind_vals.push(SqlValue::Integer(offset as i64));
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

    let expanded = tokenizer.expand_query(&opts.query);
    let primary_terms = expanded.primary_terms;
    let synonym_terms = if opts.use_synonyms {
        expanded.synonym_terms
    } else {
        Vec::new()
    };

    // Strict 3-tier candidate map: doc_id -> (tier: 3=primary FTS, 2=synonym FTS, 1=substring, raw_bm25)
    let mut cand_map: HashMap<i64, (u8, f64)> = HashMap::new();
    let cand_cap = ((limit + offset) * 10).max(120);

    // Tier 3: Primary FTS5 BM25
    if let Some(fts_q) = build_fts_or_query(&primary_terms) {
        for (doc_id, bm) in run_fts_candidates(&db, &fts_q, since_ts, opts, cand_cap)? {
            let positive_bm = bm.max(0.0);
            cand_map.insert(doc_id, (3, positive_bm));
        }
    }

    // Tier 2: Synonym expansion FTS5 BM25
    if !synonym_terms.is_empty() {
        if let Some(syn_q) = build_fts_or_query(&synonym_terms) {
            for (doc_id, bm) in run_fts_candidates(&db, &syn_q, since_ts, opts, cand_cap)? {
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

    // Tier 1: Filtered multi-piece SQL substring fallback ONLY if filtered FTS candidates < limit + offset
    let raw_low = opts.query.trim().to_lowercase();
    if cand_map.len() < limit + offset {
        let existing: HashSet<i64> = cand_map.keys().copied().collect();
        let need = (limit + offset) - cand_map.len();
        for doc_id in
            run_substring_fallback_candidates(&db, &raw_low, since_ts, opts, &existing, need)?
        {
            cand_map.insert(doc_id, (1, 1.0));
        }
    }

    let doc_ids: Vec<i64> = cand_map.keys().copied().collect();
    let sess_map = db.load_sessions_by_doc_ids(&doc_ids)?;
    let cwd_norm = opts
        .cwd
        .as_ref()
        .map(|c| c.trim().replace('\\', "/").trim_matches('/').to_lowercase())
        .filter(|s| !s.is_empty());

    let mut scored: Vec<(u8, f64, SearchHit)> = Vec::with_capacity(cand_map.len());
    for (doc_id, (tier, raw_bm25)) in cand_map {
        let Some(s) = sess_map.get(&doc_id).cloned() else {
            continue;
        };

        let title_low = s.title.to_lowercase();
        let prompts_low = s.prompts.join("\n").to_lowercase();
        let concl_low = s
            .conclusions
            .iter()
            .map(|c| c.text.to_lowercase())
            .collect::<Vec<_>>()
            .join("\n");
        let tags_low = s.tags.join(" ").to_lowercase();
        let combined_low = format!("{title_low}\n{tags_low}\n{prompts_low}\n{concl_low}");

        let mut matched_terms = Vec::new();
        let mut primary_hits = 0usize;
        for t in &primary_terms {
            if combined_low.contains(t.as_str()) {
                matched_terms.push(t.clone());
                primary_hits += 1;
            }
        }
        for t in &synonym_terms {
            if combined_low.contains(t.as_str()) {
                matched_terms.push(format!("~{t}"));
            }
        }

        let mut bonus = 1.0;
        if title_low.contains(&raw_low) {
            bonus += 0.60;
        } else if prompts_low.contains(&raw_low) || concl_low.contains(&raw_low) {
            bonus += 0.25;
        }
        if !primary_terms.is_empty() && primary_hits == primary_terms.len() {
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

        let age_days = ((now_ts - s.end).max(0.0)) / 86400.0;
        let recency_boost = 1.0 + 0.35 * (-age_days / 90.0).exp();

        let unrounded_score = raw_bm25 * bonus * recency_boost * cwd_boost;
        let (match_field, snippet) =
            extract_best_snippet(&s, &raw_low, &primary_terms, &synonym_terms);

        let hit = session_to_hit(
            s,
            tier,
            unrounded_score,
            raw_bm25,
            (recency_boost * 100.0).round() / 100.0,
            cwd_boost,
            matched_terms,
            match_field,
            snippet,
        );
        scored.push((tier, unrounded_score, hit));
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| {
                b.2.end
                    .partial_cmp(&a.2.end)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.2.canonical_id.cmp(&b.2.canonical_id))
    });

    let results: Vec<SearchHit> = scored
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(_, _, h)| h)
        .collect();
    Ok((results, primary_terms, synonym_terms))
}

/// Center a ~220-char excerpt around the first matched term so late matches are always visible!
fn centered_excerpt(text: &str, needle: &str, max_chars: usize) -> String {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let low = text.to_lowercase();
    let match_char_idx = low
        .find(needle)
        .map(|byte_idx| low[..byte_idx].chars().count());
    let Some(pos) = match_char_idx else {
        return clip_str(text, max_chars);
    };
    if pos < max_chars / 2 {
        return clip_str(text, max_chars);
    }
    let start = pos.saturating_sub(max_chars / 3);
    let body: String = text.chars().skip(start).take(max_chars).collect();
    let end = start + body.chars().count();
    let prefix = if start > 0 { "..." } else { "" };
    let suffix = if end < total_chars { "..." } else { "" };
    format!("{prefix}{body}{suffix}")
}

fn find_matching_term<'a>(haystack_low: &str, terms: &[&'a str]) -> Option<&'a str> {
    terms
        .iter()
        .copied()
        .find(|t| !t.is_empty() && haystack_low.contains(*t))
}

fn extract_best_snippet(
    s: &StoredSession,
    raw_low: &str,
    primary: &[String],
    synonyms: &[String],
) -> (String, String) {
    let mut all_terms: Vec<&str> = Vec::new();
    if !raw_low.is_empty() {
        all_terms.push(raw_low);
        for piece in raw_low.split_whitespace().take(6) {
            if !piece.is_empty() && !all_terms.contains(&piece) {
                all_terms.push(piece);
            }
        }
    }
    for x in primary.iter().chain(synonyms.iter()) {
        if !all_terms.contains(&x.as_str()) {
            all_terms.push(x.as_str());
        }
    }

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
            "（命中正文全文索引，可用 `engram show {} --mode full` 查看详情）",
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
            let raw_full = kb_root.join(&s.raw_md_path);
            if raw_full.is_file() {
                let text = fs::read_to_string(&raw_full)?;
                out = text;
            } else {
                append_summary_sections(&mut out, &s, true);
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

    let body = if force_full || meta.read_hint == "page" {
        content
    } else if let Some(fq) = filter_query.filter(|q| !q.trim().is_empty()) {
        let terms: Vec<String> = fq
            .split_whitespace()
            .map(|w| w.to_lowercase())
            .filter(|w| !w.is_empty())
            .collect();
        let mut matched = Vec::new();
        matched.push(format!(
            "# {} (read_hint: `{}` — filtered for `{}`)\n",
            meta.title, meta.read_hint, fq
        ));
        let mut hit_lines = Vec::new();
        // First try matching lines containing ALL filter terms; fallback to ANY term if none hit
        for require_all in [true, false] {
            if !hit_lines.is_empty() || (!require_all && terms.len() <= 1) {
                break;
            }
            for line in content.lines() {
                let low = line.to_lowercase();
                let ok = if require_all {
                    terms.iter().all(|t| low.contains(t.as_str()))
                } else {
                    terms.iter().any(|t| low.contains(t.as_str()))
                };
                if line.starts_with("## ") || ok {
                    hit_lines.push(clip_str(line, 400));
                }
            }
        }
        matched.extend(hit_lines);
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

/// Strictly enforces an estimated token budget INCLUDING the truncation notice overhead.
/// Guarantees `est_tokens(&out) <= max_tokens` for ALL `max_tokens` (including 0 and tiny 1..10 budgets!).
pub fn enforce_token_budget(text: &str, max_tokens: usize) -> String {
    if max_tokens == 0 {
        return String::new();
    }
    if est_tokens(text) <= max_tokens {
        return text.to_string();
    }
    let notice = format!("\n... [truncated to ~{max_tokens} token budget]\n");
    let notice_toks = est_tokens(&notice);
    if max_tokens <= notice_toks {
        return String::new();
    }
    let budget = max_tokens - notice_toks;

    let mut out = String::new();
    for line in text.lines() {
        let candidate = if out.is_empty() {
            format!("{line}\n")
        } else {
            format!("{out}{line}\n")
        };
        if est_tokens(&candidate) > budget {
            if out.is_empty() {
                let chars: Vec<char> = line.chars().collect();
                let mut lo = 0usize;
                let mut hi = chars.len();
                while lo < hi {
                    let mid = (lo + hi).div_ceil(2);
                    let probe: String = chars[..mid].iter().collect();
                    if est_tokens(&probe) <= budget {
                        lo = mid;
                    } else {
                        hi = mid - 1;
                    }
                }
                let prefix: String = chars[..lo].iter().collect();
                out.push_str(&prefix);
                out.push('\n');
            }
            break;
        }
        out = candidate;
    }
    out.push_str(&notice);
    while est_tokens(&out) > max_tokens && out.len() > notice.len() {
        let prefix_len = out.len() - notice.len();
        let prefix = &out[..prefix_len];
        let count = prefix.chars().count();
        let new_count = count.saturating_sub(8.min(count));
        let trimmed: String = prefix.chars().take(new_count).collect();
        out = format!("{trimmed}{notice}");
        if new_count == 0 {
            break;
        }
    }
    if est_tokens(&out) > max_tokens {
        return String::new();
    }
    out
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
        if !h.snippet.is_empty() {
            out.push_str(&format!("   [{}] > {}\n", h.match_field, h.snippet));
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "提示：使用 `engram show <id> --mode conclusions` 查看完整结论，或 `--mode full` 展开快照。（{}）\n",
        now_str()
    ));
    out
}
