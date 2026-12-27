pub(super) mod blocks;
pub(crate) use blocks::backfill_substring_blocks;

use super::{build_filter_clauses, SearchFilters};
use crate::db::Database;
use crate::tokenizer::question_filler;
use aho_corasick::AhoCorasick;
use anyhow::Result;
use memchr::memmem::Finder;

pub(super) enum Scan {
    Prompts,
    Summary,
    WithSource,
}

pub(super) fn run_substring_fallback_candidates(
    db: &Database,
    raw_low: &str,
    primary: &[String],
    filters: &SearchFilters,
    scan: Scan,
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
    let ranges = blocks::ranges(db, &terms)?;
    if ranges.is_empty() {
        return Ok(Vec::new());
    }
    // With several alternatives the case-insensitive automaton can lose
    // its SIMD prefilter. Fold a bounded block once and reuse byte finders.
    let finders: Vec<_> = terms.iter().map(|term| Finder::new(*term)).collect();
    let mut scratch = Vec::new();
    let matcher = AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build(&terms)?;

    // Keep metadata-only sessions. When there are no FTS hits, also inspect the
    // same winning transcript as full mode, never a discarded copy.
    let mut sql = String::from("SELECT s.doc_id, s.prompts_json");
    if !matches!(scan, Scan::Prompts) {
        sql.push_str(", s.title, s.conclusions_json, s.artifacts_json, s.asst_tail_json");
    }
    if matches!(scan, Scan::WithSource) {
        sql.push_str(
            ", sr.prompts_json, sr.asst_json FROM sessions s
             LEFT JOIN source_records sr ON sr.source_path = s.source_path
             AND sr.canonical_id = s.canonical_id",
        );
    } else {
        sql.push_str(" FROM sessions s");
    }
    let mut values = Vec::new();
    let mut clauses = build_filter_clauses(filters, &mut values);
    let bounded = ranges != [(i64::MIN, i64::MAX)];
    if bounded {
        clauses.push(format!(
            "s.doc_id BETWEEN ?{} AND ?{}",
            values.len() + 1,
            values.len() + 2
        ));
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }

    let mut stmt = db.conn.prepare(&sql)?;
    let columns = stmt.column_count();
    let mut ids = Vec::new();
    for (low, high) in ranges {
        let n = values.len();
        if bounded {
            values.extend([low.into(), high.into()]);
        }
        let mut rows = stmt.query(rusqlite::params_from_iter(&values))?;
        values.truncate(n);
        while let Some(row) = rows.next()? {
            for col in 1..columns {
                let Some(bytes) = row.get_ref(col)?.as_bytes_or_null()? else {
                    continue;
                };
                let found = if finders.len() > 1 && (256..=65536).contains(&bytes.len()) {
                    scratch.clear();
                    scratch.extend_from_slice(bytes);
                    scratch.make_ascii_lowercase();
                    finders.iter().any(|f| f.find(&scratch).is_some())
                } else {
                    matcher.is_match(bytes)
                };
                if found {
                    ids.push(row.get(0)?);
                    break;
                }
            }
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_matches_across_buffer_sizes_without_crossing_rows() -> Result<()> {
        let db = Database {
            conn: rusqlite::Connection::open_in_memory()?,
            path: Default::default(),
        };
        db.conn.execute_batch(
            "CREATE TABLE sessions(doc_id INTEGER PRIMARY KEY, prompts_json TEXT)",
        )?;
        for (i, len) in [255, 256, 65536, 65537].into_iter().enumerate() {
            let pad = ".".repeat(len - 6);
            for (offset, suffix) in [(0, "aBcDeF"), (1, "蓝色"), (2, "ABCghi"), (3, "defABC")] {
                db.conn.execute(
                    "INSERT INTO sessions VALUES(?1,?2)",
                    rusqlite::params![4 * i + offset, format!("{pad}{suffix}")],
                )?;
            }
        }
        let filters = SearchFilters {
            range: Default::default(),
            agent: None,
            scope: None,
            tag: None,
        };
        let mut ids =
            run_substring_fallback_candidates(&db, "蓝色 abcdef", &[], &filters, Scan::Prompts)?;
        ids.sort_unstable();
        assert_eq!(ids, [0, 1, 4, 5, 8, 9, 12, 13]);
        Ok(())
    }
}
