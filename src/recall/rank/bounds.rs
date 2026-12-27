//! A necessary-condition test for a page of ordinary keyword results.
//! A bucket contains timestamps and separate four-byte masks for the title,
//! summary (including tags), and assistant samples.
//! A missing window rules out the phrase in every scored field. A positive
//! bit is never evidence for a hit. Absent or damaged buckets are fully read.
use super::Database;
use crate::recall::{recency_boost, Candidates, SUMMARY_BONUS, TERMS_BONUS, TITLE_BONUS};
use anyhow::Result;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU8, Ordering};

pub(in crate::recall) const MIN_CANDIDATES: usize = 512;
const GROUP: usize = 256;
const BYTES: usize = 4096;
const SIZE: usize = BYTES + GROUP * 8;

pub(super) fn key(id: i64) -> i64 {
    id >> 8
}

pub(super) fn range(id: i64) -> (i64, i64) {
    let start = id & !(GROUP as i64 - 1);
    (start, start + (GROUP as i64 - 1))
}

pub(super) fn available(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT count(*)=4 FROM sqlite_schema
         WHERE (name='search_bounds_v1' AND type='table') OR
               (name IN ('engram_bound_i','engram_bound_u','engram_bound_d')
                AND type='trigger' AND tbl_name='sessions')",
        [],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

pub(super) fn install(tx: &Connection) -> Result<()> {
    tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS search_bounds_v1 (block INTEGER PRIMARY KEY, data BLOB NOT NULL);
             DELETE FROM search_bounds_v1;
             CREATE TRIGGER IF NOT EXISTS engram_bound_i AFTER INSERT ON sessions BEGIN
                DELETE FROM search_bounds_v1 WHERE block=(NEW.doc_id >> 8);
             END;
             CREATE TRIGGER IF NOT EXISTS engram_bound_d AFTER DELETE ON sessions BEGIN
                DELETE FROM search_bounds_v1 WHERE block=(OLD.doc_id >> 8);
             END;
             CREATE TRIGGER IF NOT EXISTS engram_bound_u AFTER UPDATE ON sessions BEGIN
                DELETE FROM search_bounds_v1 WHERE block IN (OLD.doc_id >> 8, NEW.doc_id >> 8);
             END;"
        )?;
    Ok(())
}

fn digest(block: i64, bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    // The old single union had the same size. Never interpret its bits
    // as the three disjoint fields (or allow old readers to do the reverse).
    h.update(b"engram-rank-fields-v2");
    h.update(block.to_le_bytes());
    h.update(bytes);
    h.finalize().into()
}
fn positions(bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    bytes.windows(4).map(|w| {
        let word = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        (word.wrapping_mul(0x9e37_79b1) >> 17) as usize
    })
}
// A single mask lets a hit in any assistant response inflate the best
// possible title bonus for an entire group. Partition the same 4 KiB.
#[derive(Clone, Copy)]
pub(super) enum Field {
    Title,
    Summary,
    Answer,
}
impl Field {
    fn bit(self, hash: usize) -> usize {
        let quarter = BYTES * 8 / 4;
        match self {
            Field::Title => hash & (quarter - 1),
            Field::Summary => quarter + (hash & (2 * quarter - 1)),
            Field::Answer => 3 * quarter + (hash & (quarter - 1)),
        }
    }
    fn possible(self, data: &[u8], grams: &[usize]) -> bool {
        grams.iter().all(|&hash| {
            let pos = self.bit(hash);
            data[pos / 8] & (1 << (pos % 8)) != 0
        })
    }
}
pub(super) struct Mask(Vec<AtomicU8>);
impl Mask {
    pub(super) fn new() -> Self {
        Self((0..BYTES).map(|_| AtomicU8::new(0)).collect())
    }
    pub(super) fn add(&self, field: Field, text: &str) {
        for hash in positions(text.as_bytes()) {
            let pos = field.bit(hash);
            let cell = &self.0[pos / 8];
            let bit = 1 << (pos % 8);
            if cell.load(Ordering::Relaxed) & bit == 0 {
                cell.fetch_or(bit, Ordering::Relaxed);
            }
        }
    }
    pub(super) fn save(
        self,
        tx: &Connection,
        block: i64,
        known: impl Iterator<Item = (i64, f64)>,
    ) -> Result<()> {
        let mut bytes = Vec::with_capacity(SIZE + 32);
        bytes.extend(self.0.into_iter().map(AtomicU8::into_inner));
        // All ones represents a NaN. A partial batch thus leaves every
        // omitted document unbounded until the next complete projection.
        bytes.resize(SIZE, 0xff);
        for (id, end) in known {
            if key(id) != block || !end.is_finite() {
                continue;
            }
            let at = BYTES + (id as usize % GROUP) * 8;
            bytes[at..at + 8].copy_from_slice(&end.to_le_bytes());
        }
        bytes.extend_from_slice(&digest(block, &bytes));
        tx.prepare_cached("INSERT OR REPLACE INTO search_bounds_v1 VALUES(?1,?2)")?
            .execute(params![block, bytes])?;
        Ok(())
    }
}

type Prefix = (bool, usize, usize, u8);
struct Bound {
    id: i64,
    prefix: Prefix,
    score: f64,
}
pub(in crate::recall) struct Plan {
    pub first: Vec<i64>,
    remaining: Vec<Bound>,
}
impl Plan {
    pub(in crate::recall) fn rest(self, prefix: Prefix, score: f64) -> Vec<i64> {
        let mut ids: Vec<_> = self
            .remaining
            .into_iter()
            .filter(|b| b.prefix > prefix || (b.prefix == prefix && b.score >= score))
            .map(|b| b.id)
            .collect();
        ids.sort_unstable();
        ids
    }
}

pub(in crate::recall) fn plan(
    db: &Database,
    ids: &[i64],
    candidates: &Candidates,
    (phrase, primary): (&str, &[String]),
    literal: bool,
    ref_ts: f64,
    keep: usize,
) -> Result<Option<Plan>> {
    if ids.is_empty()
        || !available(&db.conn)
        || !super::projection::available(&db.conn)
        || ids[0] <= 0
        || ids[ids.len() - 1].abs_diff(ids[0]) > ids.len() as u64 * 32
    {
        return Ok(None);
    }
    let mut first = Vec::new();
    let mut remaining = Vec::with_capacity(ids.len());
    let mut read = db
        .conn
        .prepare("SELECT data FROM search_bounds_v1 WHERE block=?1")?;
    let grams = |s: &str| positions(s.as_bytes()).take(48).collect::<Vec<_>>();
    // Testing a prefix can only overestimate the bonus. Short terms
    // have no four-byte windows and are always considered possible.
    let terms: Vec<_> = primary.iter().take(10).map(|t| grams(t)).collect();
    let positions = grams(phrase);
    for group in ids.chunk_by(|a, b| key(*a) == key(*b)) {
        let block = key(group[0]);
        let mut rows = read.query([block])?;
        let Some(row) = rows.next()? else {
            first.extend_from_slice(group);
            continue;
        };
        let data = row.get_ref(0)?.as_blob()?;
        if data.len() != SIZE + 32 || digest(block, &data[..SIZE]) != data[SIZE..] {
            first.extend_from_slice(group);
            continue;
        }
        use Field::{Answer, Summary, Title};
        let title = Title.possible(data, &positions);
        let summary = Summary.possible(data, &positions);
        let possible = title || summary || Answer.possible(data, &positions);
        // Keep the addition order of score(). Only a title, prompt,
        // conclusion or tag can qualify for the all-terms bonus.
        let mut bonus = 1.0;
        if title {
            bonus += TITLE_BONUS;
        } else if summary {
            bonus += SUMMARY_BONUS;
        }
        if !terms.is_empty()
            && terms
                .iter()
                .all(|t| Title.possible(data, t) || Summary.possible(data, t))
        {
            bonus += TERMS_BONUS;
        }
        for &id in group {
            let at = BYTES + (id as usize % GROUP) * 8;
            let end = f64::from_le_bytes(data[at..at + 8].try_into()?);
            let c = &candidates[&id];
            if !end.is_finite() || c.tier <= 1 {
                first.push(id);
                continue;
            }
            let recency = recency_boost(ref_ts, end);
            remaining.push(Bound {
                id,
                prefix: (literal && possible, c.symbols, c.coverage * 2, c.tier),
                score: c.bm25 * bonus * recency,
            });
        }
    }
    // Score enough rows to fill the prefix using the projection, plus
    // every row without a checked bound. Order among tied bounds is
    // immaterial. The second pass keeps *all* ties at the actual cutoff.
    let seed = keep.max(33);
    if remaining.len() <= seed * 2 || first.len() > ids.len() / 2 {
        return Ok(None);
    }
    remaining.select_nth_unstable_by(seed, |a, b| {
        b.prefix
            .cmp(&a.prefix)
            .then_with(|| b.score.total_cmp(&a.score))
    });
    first.extend(remaining.drain(..seed).map(|r| r.id));
    first.sort_unstable();
    Ok(Some(Plan { first, remaining }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recall::Candidate;
    use crate::recall::{backfill_search_indexes, refresh_search_projection};

    fn archive() -> Result<(tempfile::TempDir, Database)> {
        let root = tempfile::tempdir()?;
        let db = Database::open(root.path())?;
        db.conn.execute_batch(
            r#"WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<1536)
             INSERT INTO sessions SELECT n,'sid'||n,'id'||n,'codex','中文Quartz','user','/demo',0,
              n*3600.0+0.125,0,0,0,'file'||n,'raw.md','["Northern","İstanbul"]',
              '["Antwort Delta"]','[{"kind":"plan","text":"Südliche Küste"}]','[]','[]','[]','[]','hash'
              FROM ids;"#
        )?;
        refresh_search_projection(&db, 1536)?;
        Ok((root, db))
    }

    fn inputs() -> (Vec<i64>, Candidates) {
        let ids: Vec<_> = (1..=1536).collect();
        let candidates = ids
            .iter()
            .map(|&id| {
                (
                    id,
                    Candidate {
                        tier: 3,
                        symbols: 1,
                        coverage: 2,
                        bm25: 1.0,
                        ..Default::default()
                    },
                )
            })
            .collect();
        (ids, candidates)
    }

    #[test]
    fn upper_scores_cover_every_field_keep_ties_and_prune_only_weaker_rows() -> Result<()> {
        let (_dir, db) = archive()?;
        let (ids, candidates) = inputs();
        let now = 1536.0 * 3600.0 + 0.125;
        for (phrase, best) in [
            ("中文quartz", 1.0 + 0.60 + 0.35),
            ("northern\ni\u{307}stanbul", 1.0 + 0.25 + 0.35),
            ("antwort delta", 1.0),
            ("südliche küste", 1.0 + 0.25 + 0.35),
            ("a", 1.0 + 0.60 + 0.35),
        ] {
            let plan = plan(
                &db,
                &ids,
                &candidates,
                (phrase, &[phrase.into()]),
                true,
                now,
                8,
            )?
            .unwrap();
            assert!(plan.first.len() < ids.len() / 2);
            for b in plan.remaining {
                assert_eq!(b.prefix, (true, 1, 4, 3), "{phrase}");
                let exact = best * recency_boost(now, (b.id as f64) * 3600.0 + 0.125);
                assert_eq!(b.score.to_bits(), exact.to_bits(), "{phrase} {}", b.id);
            }
        }
        let p = plan(&db, &ids, &candidates, ("unavailable", &[]), true, now, 8)?.unwrap();
        assert!(p
            .remaining
            .iter()
            .all(|b| !b.prefix.0 && b.score <= 1.35 * 1.35));
        let maximum = p
            .remaining
            .iter()
            .map(|b| b.score)
            .max_by(f64::total_cmp)
            .unwrap();
        let ties: Vec<_> = p
            .remaining
            .iter()
            .filter(|b| b.score == maximum)
            .map(|b| b.id)
            .collect();
        let ids = p.rest((false, 1, 4, 3), maximum);
        assert!(!ties.is_empty());
        assert_eq!(ids, ties);
        Ok(())
    }

    #[test]
    fn edits_moves_deletes_and_damaged_blocks_cannot_hide_a_candidate() -> Result<()> {
        let (_dir, db) = archive()?;
        let (ids, candidates) = inputs();
        let read = || plan(&db, &ids, &candidates, ("missing", &[]), false, 1e9, 8);
        let keys = || -> Result<Vec<i64>> {
            let mut q = db
                .conn
                .prepare("SELECT block FROM search_bounds_v1 ORDER BY block")?;
            let rows = q.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        };
        assert_eq!(keys()?, vec![0, 1, 2, 3, 4, 5]);
        db.conn
            .execute_batch("BEGIN; UPDATE sessions SET title='changed' WHERE doc_id=400;")?;
        let p = read()?.unwrap();
        assert!((256..512).all(|id| p.first.contains(&id)));
        db.conn
            .execute_batch("ROLLBACK; BEGIN; DELETE FROM sessions WHERE doc_id=700;")?;
        assert_eq!(keys()?, vec![0, 1, 3, 4, 5]);
        db.conn
            .execute_batch("UPDATE sessions SET doc_id=0 WHERE doc_id=900;")?;
        assert_eq!(keys()?, vec![1, 4, 5]);
        db.conn.execute_batch("ROLLBACK; BEGIN; INSERT OR REPLACE INTO sessions SELECT * FROM sessions WHERE doc_id=1100;")?;
        assert!(!keys()?.contains(&4));
        db.conn.execute_batch("ROLLBACK; BEGIN; UPDATE search_bounds_v1 SET data=(SELECT data FROM search_bounds_v1 WHERE block=0) WHERE block=2;
             UPDATE search_bounds_v1 SET data=x'00' WHERE block=4;")?;
        let p = read()?.unwrap();
        for block in [2, 4] {
            assert!(ids
                .iter()
                .filter(|&&id| key(id) == block)
                .all(|id| p.first.contains(id)));
        }
        db.conn
            .execute_batch("ROLLBACK; DROP TRIGGER engram_bound_u;")?;
        assert!(read()?.is_none());
        db.conn
            .execute_batch("UPDATE sessions SET title='legacy change' WHERE doc_id=300;")?;
        backfill_search_indexes(&db, 1536)?;
        assert!(available(&db.conn));
        assert_eq!(keys()?, vec![0, 1, 2, 3, 4, 5]);
        let p = plan(&db, &ids, &candidates, ("legacy change", &[]), true, 1e9, 8)?.unwrap();
        assert!(p.remaining.iter().any(|b| key(b.id) == 1 && b.prefix.0));
        Ok(())
    }

    fn block_one(db: &Database) -> Result<Vec<u8>> {
        Ok(db.conn.query_row(
            "SELECT data FROM search_bounds_v1 WHERE block=1",
            [],
            |row| row.get(0),
        )?)
    }

    #[test]
    fn repairing_one_row_preserves_every_unchanged_preview_window() -> Result<()> {
        let (_dir, db) = archive()?;
        let messages = serde_json::to_string(&[
            "TailOnly-💡東 ΟΣ".to_owned(),
            "İstanbul \n ΠΣ\\引用".to_owned(),
            "He\0llo!".to_owned(),
            format!("{}...", "中𠀀a".repeat(400)),
        ])?;
        db.conn.execute(
            "UPDATE sessions SET asst_tail_json=?1, title='在途 Titel',
             prompts_json='[\"PromptΟΣ\",\"新しい\"]',
             conclusions_json='[{\"kind\":\"plan\",\"text\":\"Südliche Δelta\"}]'
             WHERE doc_id=300",
            [messages],
        )?;
        // Establish the reference mask via the existing full backfill.
        db.conn.execute_batch("DROP TRIGGER engram_bound_i;")?;
        backfill_search_indexes(&db, 1536)?;
        let reference = block_one(&db)?;
        db.conn.execute_batch(
            "UPDATE sessions SET wiki_pages_json='[\"next.md\"]' WHERE doc_id=257;",
        )?;
        refresh_search_projection(&db, 1536)?;
        assert_eq!(reference, block_one(&db)?);
        Ok(())
    }

    #[test]
    fn repair_keeps_unverified_slots_out_of_pruning() -> Result<()> {
        let (_dir, db) = archive()?;
        db.conn.execute_batch(
            r#"UPDATE search_projection_v1 SET data=(SELECT data FROM search_projection_v1 WHERE doc_id=300) WHERE doc_id=301;
               UPDATE search_projection_v1 SET data=x'00' WHERE doc_id=302;
               UPDATE search_projection_v1 SET data='invalid' WHERE doc_id=303;
               UPDATE search_projection_v1 SET data=x'' WHERE doc_id=304;
               DELETE FROM sessions WHERE doc_id=305;
               CREATE TEMP TABLE stale AS SELECT * FROM search_projection_v1 WHERE doc_id BETWEEN 306 AND 309;
               UPDATE sessions SET canonical_id='other' WHERE doc_id=306;
               UPDATE sessions SET end_ts=end_ts+1 WHERE doc_id=307;
               UPDATE sessions SET asst_tail_json='["a","b","c","d","e"]' WHERE doc_id=308;"#,
        )?;
        db.conn.execute(
            "UPDATE sessions SET asst_tail_json=?1 WHERE doc_id=309",
            [serde_json::to_string(&["中".repeat(1204)])?],
        )?;
        db.conn.execute_batch(
            "INSERT OR REPLACE INTO search_projection_v1 SELECT * FROM stale;
             UPDATE sessions SET tags_json='[]' WHERE doc_id=257;",
        )?;
        refresh_search_projection(&db, 1535)?;
        let bytes = block_one(&db)?;
        let (ids, candidates) = inputs();
        let p = plan(&db, &ids, &candidates, ("absent", &[]), true, 1e9, 8)?.unwrap();
        for id in 300..=310 {
            let at = BYTES + (id as usize % GROUP) * 8;
            let end = f64::from_le_bytes(bytes[at..at + 8].try_into()?);
            if (301..=309).contains(&id) {
                assert!(end.is_nan() && p.first.contains(&id), "{id}");
            } else {
                assert_eq!(end, id as f64 * 3600.0 + 0.125);
            }
        }
        Ok(())
    }

    #[test]
    fn corrupt_previews_and_failed_writes_roll_back_all_repaired_groups() -> Result<()> {
        let (_dir, db) = archive()?;
        let count = || -> Result<i64> {
            Ok(db.conn.query_row(
                "SELECT (SELECT count(*) FROM search_projection_v1 WHERE doc_id IN (257,513))
                 + (SELECT count(*) FROM search_bounds_v1 WHERE block IN (1,2))",
                [],
                |row| row.get(0),
            )?)
        };
        db.conn.execute_batch(
            "CREATE TEMP TABLE saved AS SELECT * FROM search_projection_v1 WHERE doc_id=600;
             UPDATE sessions SET asst_tail_json='[1]' WHERE doc_id=600;
             INSERT OR REPLACE INTO search_projection_v1 SELECT * FROM saved;
             UPDATE sessions SET tags_json='[]' WHERE doc_id IN (257,513);",
        )?;
        let err = refresh_search_projection(&db, 1536).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::FromSqlConversionFailure(15, _, _))
        ));
        assert_eq!(count()?, 0);
        for invalid in ["CAST(x'ff' AS TEXT)", "x'5b5d'", "'[true]'"] {
            db.conn.execute_batch(&format!(
                "UPDATE sessions SET asst_tail_json={invalid} WHERE doc_id=600;
                 INSERT OR REPLACE INTO search_projection_v1 VALUES(600,x'');"
            ))?;
            let err = refresh_search_projection(&db, 1536).unwrap_err();
            assert!(matches!(
                err.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::FromSqlConversionFailure(15, _, _))
            ));
            assert_eq!(count()?, 0);
        }
        db.conn.execute_batch(
            "UPDATE sessions SET asst_tail_json='[]' WHERE doc_id=600;
             CREATE TRIGGER failed_write BEFORE INSERT ON search_bounds_v1 WHEN NEW.block=2
             BEGIN SELECT RAISE(ABORT,'failed bound write'); END;",
        )?;
        let err = refresh_search_projection(&db, 1536).unwrap_err();
        assert!(err.to_string().contains("failed bound write"));
        assert_eq!(count()?, 0);
        db.conn.execute_batch("DROP TRIGGER failed_write;")?;
        refresh_search_projection(&db, 1536)?;
        assert_eq!(count()?, 4);
        Ok(())
    }
    #[test]
    fn repair_rejects_unexpected_previews_on_changed_and_retained_rows() -> Result<()> {
        let (_dir, db) = archive()?;
        for (id, sample) in [
            (300, vec!["文".repeat(1200)]),
            (301, vec![format!("{}...", "🚀".repeat(1200))]),
            (302, vec!["t".repeat(1201)]),
            (303, vec!["a".repeat(1203)]),
            (304, vec!["extra".to_owned(); 5]),
            (305, vec!["旧".repeat(32000)]),
        ] {
            db.conn.execute(
                "UPDATE sessions SET asst_tail_json=?1 WHERE doc_id=?2",
                params![serde_json::to_string(&sample)?, id],
            )?;
        }
        for changed in [true, false] {
            if !changed {
                db.conn
                    .execute_batch("UPDATE sessions SET tags_json='[]' WHERE doc_id=257;")?;
            }
            refresh_search_projection(&db, 1536)?;
            let bytes = block_one(&db)?;
            for id in 300..=305 {
                let at = BYTES + (id % GROUP) * 8;
                let end = f64::from_le_bytes(bytes[at..at + 8].try_into()?);
                assert_eq!(end.is_nan(), id > 301, "{changed} {id}");
            }
        }
        Ok(())
    }

    #[test]
    fn grouped_title_tag_and_legacy_bounds_never_hide_a_winner() -> Result<()> {
        let (_dir, db) = archive()?;
        let (ids, candidates) = inputs();
        let now = 1536.0 * 3600.0 + 0.125;
        db.conn.execute(
            "UPDATE sessions SET tags_json='[\"TagMember\"]' WHERE doc_id=300",
            [],
        )?;
        refresh_search_projection(&db, 1536)?;
        let check = || {
            plan(
                &db,
                &ids,
                &candidates,
                ("unavailable", &["tagmember".into(), "quartz".into()]),
                false,
                now,
                8,
            )
        };
        let result = check()?.unwrap();
        let scored = result.remaining.iter().find(|r| key(r.id) == 1).unwrap();
        let expected = (1.0 + 0.35) * recency_boost(now, (scored.id as f64) * 3600.0 + 0.125);
        assert_eq!(scored.score.to_bits(), expected.to_bits());
        db.conn.execute(
            "UPDATE sessions SET wiki_pages_json='[\"p.md\"]' WHERE doc_id=257",
            [],
        )?;
        refresh_search_projection(&db, 1536)?;
        let row = check()?
            .unwrap()
            .remaining
            .into_iter()
            .find(|r| r.id == scored.id)
            .unwrap();
        assert_eq!(row.score.to_bits(), expected.to_bits());
        // Prior single-field masks use the same byte count. A correct
        // digest of the legacy layout must still force exact scoring.
        let mut old = block_one(&db)?;
        let mut hash = Sha256::new();
        hash.update(1_i64.to_le_bytes());
        hash.update(&old[..SIZE]);
        old[SIZE..].copy_from_slice(&hash.finalize());
        db.conn
            .execute("UPDATE search_bounds_v1 SET data=?1 WHERE block=1", [old])?;
        let exact = check()?.unwrap();
        assert!((256..512).all(|id| exact.first.contains(&id)));
        Ok(())
    }
}
