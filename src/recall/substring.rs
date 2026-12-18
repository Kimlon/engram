use super::{build_filter_clauses, SearchFilters};
use crate::db::Database;
use crate::tokenizer::question_filler;
use aho_corasick::AhoCorasick;
use anyhow::Result;

pub(super) fn run_substring_fallback_candidates(
    db: &Database,
    raw_low: &str,
    primary: &[String],
    filters: &SearchFilters,
    scan_source_records: bool,
) -> Result<Vec<i64>> {
    let terms: Vec<_> = raw_low
        .split(|c: char| c.is_whitespace() || ",，、;；".contains(c))
        .filter(|s| !s.is_empty())
        .filter(|s| !question_filler(s) || primary.iter().any(|p| p == s))
        .take(6)
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    // Match SQLite lower() on the stored text without allocating a lowercase copy.
    let matcher = AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build(terms)?;

    // Keep metadata-only sessions. When there are no FTS hits, also inspect the
    // same winning transcript as full mode, never a discarded copy.
    let (fields, join) = if scan_source_records {
        (
            ", sr.prompts_json, sr.asst_json",
            " LEFT JOIN source_records sr ON sr.source_path = s.source_path
             AND sr.canonical_id = s.canonical_id",
        )
    } else {
        ("", "")
    };
    let mut sql = format!(
        "SELECT s.doc_id, s.title, s.prompts_json, s.conclusions_json,
                s.artifacts_json, s.asst_tail_json{fields}
         FROM sessions s{join}"
    );
    let mut values = Vec::new();
    let clauses = build_filter_clauses(filters, &mut values);
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }

    let mut stmt = db.conn.prepare(&sql)?;
    let columns = stmt.column_count();
    let mut rows = stmt.query(rusqlite::params_from_iter(&values))?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        for col in 1..columns {
            let Some(bytes) = row.get_ref(col)?.as_bytes_or_null()? else {
                continue;
            };
            if matcher.is_match(bytes) {
                ids.push(row.get(0)?);
                break;
            }
        }
    }
    Ok(ids)
}
