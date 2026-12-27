//! Score every candidate against the same locked archive. Stream full rows
//! so malformed JSON fails even for a session outside the requested page.
use crate::builder::KbReadLock;
use crate::db::{Database, StoredSession};
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::Path;

pub(super) mod bounds;
mod projection;
pub(crate) use projection::{
    backfill_search_projection, project_new_archive, projection_audit_text,
    refresh_search_projection,
};

// Called only after proving sessions fill [1, max]. Projection rows are
// written after validating each entire session, including the empty marker
// for a large row. Inserts, updates and deletes invalidate them atomically.
pub(super) fn complete_projection(db: &Database, max: i64) -> bool {
    projection::available(&db.conn)
        && db
            .conn
            .query_row(
                "SELECT (SELECT min(doc_id) FROM search_projection_v1) IS 1
            AND (SELECT max(doc_id) FROM search_projection_v1) IS ?1
            AND (SELECT count(*) FROM search_projection_v1)=?1",
                [max],
                |row| row.get(0),
            )
            .unwrap_or(false)
}

pub(super) enum Input<'a> {
    Full(&'a StoredSession),
    Projected(projection::Projected<'a>),
}

impl Input<'_> {
    pub fn metadata(&self) -> (i64, &str, &str, f64) {
        match self {
            Self::Full(s) => (s.doc_id, &s.canonical_id, &s.cwd, s.end),
            Self::Projected(s) => (s.id, s.canonical_id, s.cwd, s.end),
        }
    }
    pub fn title(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Full(s) => s.title.to_lowercase().into(),
            Self::Projected(s) => s.title.into(),
        }
    }
    pub fn prompts(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Full(s) => s.prompts.join("\n").to_lowercase().into(),
            Self::Projected(s) => s.prompts.into(),
        }
    }
    pub fn conclusions(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Full(s) => projection::conclusions(s).into(),
            Self::Projected(s) => s.conclusions.into(),
        }
    }
    pub fn tags(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Full(s) => s.tags.join(" ").to_lowercase().into(),
            Self::Projected(s) => s.tags.into(),
        }
    }
    pub fn original(&self) -> Option<&StoredSession> {
        match self {
            Self::Full(s) => Some(s),
            Self::Projected(_) => None,
        }
    }
}

pub(super) fn score_all<T: Send>(
    db: &Database,
    root: &Path,
    lock: &KbReadLock,
    ids: &[i64],
    literal: Option<&str>,
    score: impl Fn(Input<'_>) -> T + Sync,
    out: &mut Vec<T>,
) -> Result<Option<HashMap<i64, StoredSession>>> {
    // Small result sets can reuse the decoded sessions when rendering hits.
    if ids.len() <= 32 {
        let rows = db.load_sessions_by_doc_ids(ids)?;
        out.extend(rows.values().map(|s| score(Input::Full(s))));
        return Ok(Some(rows));
    }

    let projection = literal.filter(|_| lock.is_held() && projection::available(&db.conn));
    let visit = |reader: &Database, chunk: &[i64], part: &mut Vec<T>| -> Result<()> {
        let missing;
        let uncached = if let Some(query) = projection {
            let before = part.len();
            match projection::visit(reader, chunk, query, |s| {
                part.push(score(Input::Projected(s)))
            }) {
                Ok(rows) => {
                    missing = rows;
                    missing.as_slice()
                }
                Err(_) => {
                    part.truncate(before);
                    chunk
                }
            }
        } else {
            chunk
        };
        reader.visit_sessions_by_doc_ids(uncached, |s| part.push(score(Input::Full(&s))))?;
        Ok(())
    };
    // Never share a connection across threads. Extra readers are useful
    // only for broad queries, and require the archive's shared read lock.
    // Reading a projection is much cheaper than decoding full session
    // JSON. Opening several extra connections for a small page costs more
    // than scoring its candidates on the already checked reader.
    let per_reader = if projection.is_some() { 720 } else { 192 };
    let readers = if ids.len() >= 2 * per_reader && lock.is_held() {
        (ids.len() / per_reader)
            .min(rayon::current_num_threads())
            .min(6)
    } else {
        1
    };
    if readers >= 2 {
        let size = ids.len().div_ceil(readers);
        let (first, rest) = ids.split_at(size);
        let mut groups = None;
        let before = out.len();
        rayon::in_place_scope(|scope| {
            scope.spawn(|_| {
                groups = Some(
                    rest.par_chunks(size)
                        .map(|chunk| -> Result<Vec<_>> {
                            let reader = Database::open_for_search(root, lock)?;
                            reader.ensure_consistent_for_read(root)?;
                            let mut part = Vec::with_capacity(chunk.len());
                            visit(&reader, chunk, &mut part)?;
                            Ok(part)
                        })
                        .collect::<Result<Vec<_>>>(),
                );
            });
            visit(db, first, out)
        })?;
        // Extra readers may be unavailable. Replay exactly once on the
        // original connection without retaining any partially scored rows.
        if let Some(Ok(groups)) = groups {
            out.extend(groups.into_iter().flatten());
            return Ok(None);
        }
        out.truncate(before);
    }
    visit(db, ids, out)?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_and_small_batches_read_every_candidate_including_invalid_fields() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join(if cfg!(windows) {
            "archive #1%"
        } else {
            "archive #1%?"
        });
        let db = Database::open(&root)?;
        db.conn.execute_batch(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<513)
             INSERT INTO sessions SELECT n,'sid'||n,'id'||n,'codex','Title','user','/demo',0,0,
              0,0,0,'file'||n,'raw.md','[]','[]','[]','[]','[]','[]','[]','hash' FROM ids;",
        )?;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build()?;
        let read = |n| -> Result<()> {
            pool.install(|| {
                let lock = KbReadLock::acquire(&root)?;
                let reader = Database::open_for_search(&root, &lock)?;
                let ids: Vec<_> = (1..=n).collect();
                let mut output = Vec::new();
                let rows = score_all(
                    &reader,
                    &root,
                    &lock,
                    &ids,
                    Some(""),
                    |s| s.metadata().0,
                    &mut output,
                )?;
                assert_eq!(rows.is_some(), n <= 32);
                output.sort_unstable();
                assert_eq!(output, ids);
                Ok(())
            })
        };
        for n in [0, 1, 31, 32, 33, 383, 384, 513] {
            read(n)?;
        }
        // A current projection and an older database must visit the same IDs.
        refresh_search_projection(&db, 513)?;
        assert!(projection::available(&db.conn));
        for n in [0, 1, 31, 32, 33, 383, 384, 513] {
            read(n)?;
        }
        // Even JSON outside the columns used for scoring must be checked.
        db.conn
            .execute_batch("UPDATE sessions SET artifacts_json='invalid' WHERE doc_id=512")?;
        read(511)?;
        assert!(read(513).is_err());
        drop(db);
        assert!(read(513).is_err());
        Ok(())
    }

    #[test]
    fn broad_postings_preserve_scores_and_count_each_concept_once() -> Result<()> {
        use crate::recall::{count_concepts, run_fts_candidates, Candidate, SearchFilters};
        use crate::tokenizer::QueryConcept;
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let db = Database::open(root)?;
        db.conn.execute_batch(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<8193)
             INSERT INTO sessions SELECT n,'sid'||n,'id'||n,'codex','Title','user','/demo',0,0,
              0,0,0,'file'||n,'raw.md','[]','[]','[]','[]','[]','[]','[]','hash' FROM ids;
             INSERT INTO sessions_fts(rowid,title_tok,body_tok)
                SELECT doc_id,'alpha',CASE WHEN doc_id % 2=1 THEN 'beta' ELSE 'other' END
                FROM sessions WHERE doc_id NOT IN (4599,5001);
             INSERT INTO session_chunks VALUES
                (1,2,'assistant',0,0,30),(2,1,'assistant',0,0,30),(3,2,'assistant',0,20,50),
                (4,99999,'assistant',0,0,30);
             INSERT INTO sessions_fts(rowid,body_tok)
                VALUES(-1,'alpha beta'),(-2,'alpha'),(-3,'alpha beta beta'),(99999,'alpha'),
                      (-4,'orphan alpha'),(-5,'missing beta'),(0,'no session alpha');",
        )?;
        db.checkpoint_and_close()?;
        // Directly compare against the fully joined, unbounded SQL query.
        // Both worker counts can use the same dense shortcut.
        let joined = || -> Result<_> {
            let db = Database::open_readonly(root)?;
            let mut stmt = db.conn.prepare(
                "SELECT s.doc_id, -bm25(sessions_fts,10.0,8.0,5.0,6.0,4.0,1.5)
                 FROM sessions_fts
                 LEFT JOIN session_chunks c ON c.chunk_id=-sessions_fts.rowid
                 JOIN sessions s ON s.doc_id=coalesce(c.doc_id,sessions_fts.rowid)
                 WHERE sessions_fts MATCH 'alpha OR beta'",
            )?;
            let mut scores = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?.max(0.0).to_bits()))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            scores.sort_unstable();
            Ok(scores)
        };
        let read_postings = |threads, reader_path: &Path, primary| -> Result<_> {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()?
                .install(|| {
                    let lock = KbReadLock::acquire(root)?;
                    let reader = Database::open_for_search(root, &lock)?;
                    let filters = SearchFilters {
                        agent: None,
                        scope: None,
                        tag: None,
                        range: Default::default(),
                    };
                    let mut scores = Vec::new();
                    run_fts_candidates(
                        &reader,
                        reader_path,
                        &lock,
                        "alpha OR beta",
                        &filters,
                        primary,
                        &mut |rows| {
                            scores.extend(rows.iter().map(|&(id, bm)| (id, bm.to_bits())));
                        },
                    )?;
                    scores.sort_unstable();
                    Ok(scores)
                })
        };
        let scan = |threads, path: &Path| read_postings(threads, path, None);
        let primary = || {
            let candidates = (1..=8193)
                .filter(|&id| id == 2 || id % 3 == 1)
                .map(|id| (id, Candidate::default()))
                .collect();
            crate::recall::primary_bitmap(&candidates).unwrap()
        };
        let serial = scan(1, root)?;
        assert_eq!(serial, joined()?);
        assert_eq!(serial.len(), 8193 - 2 + 3);
        // No projection has validated the rows of this legacy archive.
        assert_eq!(read_postings(2, root, Some(primary()))?, serial);
        assert_eq!(scan(2, root)?, serial);
        // An inaccessible secondary reader must resume the first cursor
        // without duplicating the chunk or the row on either side of the cut.
        assert_eq!(scan(2, &root.join("missing"))?, serial);
        let db = Database::open(root)?;
        refresh_search_projection(&db, 8193)?;
        db.checkpoint_and_close()?;
        assert_eq!(scan(2, root)?, serial);
        let selected: Vec<_> = serial
            .iter()
            .copied()
            .filter(|&(id, _)| id == 2 || id % 3 == 1)
            .collect();
        assert!(selected.len() < serial.len());
        assert_eq!(read_postings(1, root, Some(primary()))?, selected);
        assert_eq!(read_postings(2, root, Some(primary()))?, selected);
        assert_eq!(
            read_postings(2, &root.join("missing"), Some(primary()))?,
            selected
        );
        // A non-positive chunk ID can redirect even a positive posting.
        // This one is above max(doc_id) and would be lost by a range scan.
        let db = Database::open(root)?;
        db.conn
            .execute_batch("INSERT INTO session_chunks VALUES (-99999,7,'assistant',0,0,30);")?;
        db.checkpoint_and_close()?;
        let redirected = scan(1, root)?;
        assert_eq!(redirected, joined()?);
        assert_eq!(redirected.len(), serial.len() + 1);
        assert_eq!(scan(2, root)?, redirected);
        assert_eq!(read_postings(2, root, Some(primary()))?, redirected);
        // Orphan postings in the middle of the doc_id range must still be
        // rejected when the join uses the covering index.
        let db = Database::open(root)?;
        db.conn.execute_batch(
            "DELETE FROM session_chunks WHERE chunk_id=-99999;
             DELETE FROM sessions WHERE doc_id IN (4095,6144);",
        )?;
        db.checkpoint_and_close()?;
        let mut sparse = serial;
        sparse.retain(|(id, _)| !matches!(id, 4095 | 6144));
        assert_eq!(sparse, joined()?);
        assert_eq!(scan(1, root)?, sparse);
        assert_eq!(scan(2, root)?, sparse);
        assert_eq!(read_postings(2, root, Some(primary()))?, sparse);
        let db = Database::open_readonly(root)?;
        let mut candidates: crate::recall::Candidates = [1, 2, 4]
            .into_iter()
            .map(|i| (i, Candidate::default()))
            .collect();
        let groups = [
            QueryConcept {
                terms: vec!["alpha".into()],
                exact_symbol: true,
            },
            QueryConcept {
                terms: vec!["beta".into()],
                exact_symbol: false,
            },
        ];
        count_concepts(&db, &groups, &mut candidates, &Default::default())?;
        assert_eq!(candidates.len(), 3);
        for (id, count) in [(1, 2), (2, 2), (4, 1)] {
            assert_eq!(
                (candidates[&id].coverage, candidates[&id].symbols),
                (count, 1)
            );
        }
        Ok(())
    }
}
