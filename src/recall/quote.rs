//! Narrow literal lookups to adjacent indexed terms. FTS is only a shortlist:
//! the exact quote and its coordinates must come from one winning message.
use super::{build_filter_clauses, match_position, quote_fts_term, SearchFilters, SourceMatch};
use crate::db::{Database, SourceRecordRow};
use crate::model::Role;
use crate::tokenizer::Tokenizer;
use anyhow::Result;
use rusqlite::types::Value;
use std::collections::HashMap;

#[derive(Clone, Copy)]
pub(super) struct Position {
    role: Role,
    index: usize,
    start: usize,
}

impl Position {
    pub(super) fn resolve<'a>(
        self,
        rec: &'a SourceRecordRow,
        query: &str,
    ) -> Option<SourceMatch<'a>> {
        let text = messages(rec, self.role).get(self.index)?;
        Some(SourceMatch {
            role: self.role.label(),
            index: self.index,
            start: self.start,
            length: query.chars().count(),
            text,
        })
    }
}

fn messages(rec: &SourceRecordRow, role: Role) -> &[String] {
    match role {
        Role::Assistant => &rec.asst,
        Role::Prompt => &rec.prompts,
    }
}

pub(super) fn repeated(rec: &SourceRecordRow, hit: &SourceMatch<'_>, query: &str) -> bool {
    let other = if hit.role == "prompt" {
        Role::Assistant
    } else {
        Role::Prompt
    };
    hit.value().to_lowercase() == query
        && messages(rec, other)
            .iter()
            .any(|m| m.to_lowercase().contains(query))
}

#[derive(Clone, Copy)]
struct Chunk {
    index: usize,
    start: usize,
    end: usize,
}

fn locate(
    rec: &SourceRecordRow,
    role: Role,
    query: &str,
    chunk: Option<Chunk>,
) -> Option<Position> {
    let parts = messages(rec, role);
    let locate = |index: usize, text: &str| {
        let lower = text.to_lowercase();
        let at = lower.find(query)?;
        Some(Position {
            role,
            index,
            start: match_position(text, &lower, at),
        })
    };
    if let Some(c) = chunk {
        if let Some(text) = parts.get(c.index) {
            let window: String = text
                .chars()
                .skip(c.start)
                .take(c.end.saturating_sub(c.start))
                .collect();
            if let Some(mut pos) = locate(c.index, &window) {
                pos.start += c.start;
                return Some(pos);
            }
        }
    }
    // An indexed head/tail can contain several messages. Prefer final answers,
    // then the latest matching reply. Never join adjacent turns into a quote.
    if role == Role::Assistant {
        for t in rec
            .timeline
            .iter()
            .rev()
            .filter(|t| t.role == role && t.phase == crate::model::Phase::FinalAnswer)
        {
            if let Some(pos) = parts.get(t.index).and_then(|s| locate(t.index, s)) {
                return Some(pos);
            }
        }
    }
    parts
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, text)| locate(i, text))
}

pub(super) fn verify(
    db: &Database,
    filters: &SearchFilters<'_>,
    tokenizer: &Tokenizer,
    query: &str,
    role: Role,
    candidates: usize,
) -> Result<HashMap<i64, Position>> {
    // Search the same token stream as the index. Adjacent pairs survive cuts
    // at a quote's edges; longer overlaps help disambiguate common pairs.
    let tokens = tokenizer.tokenize_units(query, true);
    let tokens = &tokens[..tokens.len().min(16)];
    let mut phrases = Vec::new();
    for n in [2, 3] {
        for words in tokens.windows(n) {
            if let Some(s) = quote_fts_term(&words.join(" ")) {
                phrases.push(s);
            }
        }
    }
    if phrases.is_empty() {
        phrases.extend(tokens.iter().filter_map(|t| quote_fts_term(t)));
    }
    if phrases.is_empty() {
        return Ok(HashMap::new());
    }
    let column = match role {
        Role::Assistant => "body_tok",
        Role::Prompt => "prompts_tok",
    };
    let mut params = vec![Value::Text(format!("{column}: ({})", phrases.join(" OR ")))];
    let predicates = build_filter_clauses(filters, &mut params);
    type Shortlist = Vec<(i64, String, Option<Chunk>)>;
    let collect = |sql: &str| -> Result<Option<Shortlist>> {
        let mut stmt = db.conn.prepare(sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(&params))?;
        let mut shortlist = Vec::new();
        while let Some(row) = rows.next()? {
            let Some(id) = row.get::<_, Option<i64>>(0)? else {
                // A posting without a session would consume a slot. Let the
                // original join discard such rows before its LIMIT instead.
                return Ok(None);
            };
            if shortlist.iter().any(|&(other, _, _)| id == other) {
                continue;
            }
            let chunk = match row.get::<_, Option<usize>>(2)? {
                Some(index) => Some(Chunk {
                    index,
                    start: row.get(3)?,
                    end: row.get(4)?,
                }),
                None => None,
            };
            shortlist.push((id, row.get::<_, String>(1)?, chunk));
            if shortlist.len() == 16 {
                break;
            }
        }
        Ok(Some(shortlist))
    };
    // For a broad unrestricted lookup, rank first and only read the sessions
    // for the 48 leading postings. Keep both sort keys, including ties.
    let fast = if candidates >= 128 && predicates.is_empty() {
        collect(
            "WITH top AS MATERIALIZED (
                    SELECT rowid, rank FROM sessions_fts WHERE sessions_fts MATCH ?1
                    ORDER BY rank, rowid LIMIT 48
                )
                SELECT s.doc_id, s.canonical_id, c.msg_idx, c.char_start, c.char_end
                FROM top LEFT JOIN session_chunks c ON c.chunk_id = -top.rowid
                LEFT JOIN sessions s ON s.doc_id = COALESCE(c.doc_id, top.rowid)
                ORDER BY top.rank, top.rowid",
        )?
    } else {
        None
    };
    let shortlist = if let Some(rows) = fast {
        rows
    } else {
        let mut sql = String::from(
            "SELECT s.doc_id, s.canonical_id, c.msg_idx, c.char_start, c.char_end
         FROM sessions_fts
         LEFT JOIN session_chunks c ON c.chunk_id=-sessions_fts.rowid
         JOIN sessions s ON s.doc_id=COALESCE(c.doc_id, sessions_fts.rowid)
         WHERE sessions_fts MATCH ?1",
        );
        for clause in predicates {
            sql.push_str(" AND ");
            sql.push_str(&clause);
        }
        // An invariant pool preserves the ordering between preview and later pages.
        sql.push_str(" ORDER BY rank, sessions_fts.rowid LIMIT 48");
        collect(&sql)?.ok_or_else(|| anyhow::anyhow!("missing session ID in quote query"))?
    };
    let mut found = HashMap::new();
    if !shortlist.is_empty() {
        let ids = shortlist.iter().map(|x| x.1.as_str()).collect::<Vec<_>>();
        db.visit_winners(&ids, |i, rec| {
            let (id, _, chunk) = shortlist[i];
            if let Some(pos) = locate(&rec, role, query, chunk) {
                found.insert(id, pos);
            }
        })?;
    }
    Ok(found)
}

/// A technical name in one answer and an option in another are not evidence
/// for the same choice. Keep the original order on ties.
pub(super) fn choice_answer(
    db: &Database,
    ids: &[&str],
    groups: &[super::QueryConcept],
    primary: &[String],
) -> Result<Option<usize>> {
    if ids.len() < 2 {
        return Ok(None);
    }
    let mut best = None;
    db.visit_winners(ids, |i, rec| {
        for text in &rec.asst {
            let folded = text.to_lowercase();
            if groups.iter().any(|g| g.exact_symbol && !g.matches(&folded)) {
                continue;
            }
            // Include modifiers even if the tokenizer treats them as generic.
            let score = primary
                .iter()
                .filter(|w| folded.contains(w.as_str()))
                .count();
            if score > 0 && best.is_none_or(|(n, _)| score > n) {
                best = Some((score, i));
            }
        }
    })?;
    Ok(best.map(|(_, i)| i))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_shortlist_filters_before_limit_and_refills_after_orphan_postings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(dir.path())?;
        db.conn.execute_batch(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<128)
             INSERT INTO sessions SELECT n,'sid'||n,'id'||n,
                CASE WHEN n<=64 THEN 'codex' ELSE 'claude' END,
                'title','user','/demo',0,1,1,1,1,'file'||n,'raw.md',
                '[]','[]','[]','[]','[]','[]','[]','hash' FROM ids;
             INSERT INTO source_records(source_path,canonical_id,native_id,agent,source_priority,
                 msgs,raw_chars,title,title_src,cwd,start_ts,end_ts,prompts_json,asst_json)
                SELECT source_path,canonical_id,id,agent,1,1,10,title,title_src,cwd,0,1,
                    '[]','[\"alpha beta\"]' FROM sessions;
             INSERT INTO sessions_fts(rowid,body_tok) SELECT doc_id,'alpha beta' FROM sessions;",
        )?;
        let tokenizer = Tokenizer::new(&[], &[]);
        let check = |agent, first, count| -> Result<()> {
            let filters = SearchFilters {
                agent,
                range: Default::default(),
                scope: None,
                tag: None,
            };
            let rows = verify(
                &db,
                &filters,
                &tokenizer,
                "alpha beta",
                Role::Assistant,
                count,
            )?;
            assert!(rows
                .values()
                .all(|r| r.index == 0 && r.start == 0 && r.role == Role::Assistant));
            let mut ids = rows.into_keys().collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, (first..first + 16).collect::<Vec<_>>());
            Ok(())
        };
        check(None, 1, 128)?;
        check(None, 1, 127)?;
        check(Some("claude"), 65, 128)?;
        // Leave the original FTS results ahead of all surviving documents.
        db.conn
            .execute_batch("DELETE FROM sessions WHERE doc_id<=60;")?;
        check(None, 61, 128)?;
        check(None, 61, 127)?;
        check(Some("claude"), 65, 128)?;
        // The 48-row budget applies before deduplication. The negative
        // row IDs of these tied chunks precede every session posting.
        db.conn.execute_batch(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<48)
             INSERT INTO session_chunks SELECT n,65,'assistant',0,0,10 FROM ids;
             INSERT INTO sessions_fts(rowid,body_tok)
                SELECT -chunk_id,'alpha beta' FROM session_chunks;",
        )?;
        let filters = SearchFilters {
            agent: None,
            range: Default::default(),
            scope: None,
            tag: None,
        };
        for count in [127, 128] {
            let rows = verify(
                &db,
                &filters,
                &tokenizer,
                "alpha beta",
                Role::Assistant,
                count,
            )?;
            assert_eq!(rows.into_keys().collect::<Vec<_>>(), [65]);
        }
        Ok(())
    }
}
