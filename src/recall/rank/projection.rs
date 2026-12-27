//! Optional, rebuildable projection of the text needed by broad searches.
//! A row here is usable only while its entire source row remains untouched.
//! Changes made by older clients invalidate it in the same transaction.
use super::{bounds, Database, StoredSession};
use crate::db::SessionUpsertEntry;
use crate::recall::MIN_PROJECTION_SESSIONS;
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};

const MASK: usize = 128;
const MAX_BYTES: usize = 3072;

pub(super) fn available(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT count(*)=4 FROM sqlite_master
         WHERE (name='search_projection_v1' AND type='table') OR
               (name IN ('engram_rank_i','engram_rank_d','engram_rank_u')
                AND type='trigger' AND tbl_name='sessions')",
        [],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

// A missing four-byte sequence proves absence in every assistant preview.
// Any possible match still goes through the original, per-message check.
fn positions(bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    bytes.windows(4).map(|w| {
        let word = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        (word.wrapping_mul(0x9e37_79b1) >> 22) as usize
    })
}

fn digest(id: i64, data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(id.to_le_bytes());
    h.update(data);
    h.finalize().into()
}

pub(super) fn conclusions(s: &StoredSession) -> String {
    s.conclusions
        .iter()
        .map(|c| c.text.to_lowercase())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
fn encode(s: &StoredSession) -> Vec<u8> {
    encode_with_mask(s, None)
}
fn encode_with_mask(s: &StoredSession, mask: Option<&bounds::Mask>) -> Vec<u8> {
    // Very long summaries take the normal path and do not grow this index.
    let mut data = Vec::with_capacity(512);
    data.extend_from_slice(&s.end.to_le_bytes());
    for (index, field) in [
        s.canonical_id.as_str(),
        s.cwd.as_str(),
        &s.title.to_lowercase(),
        &s.prompts.join("\n").to_lowercase(),
        &conclusions(s),
        &s.tags.join(" ").to_lowercase(),
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(mask) = mask {
            match index {
                2 => mask.add(bounds::Field::Title, field),
                3..=5 => mask.add(bounds::Field::Summary, field),
                _ => {}
            }
        }
        if data.len() + field.len() + MASK + 34 > MAX_BYTES {
            return Vec::new();
        }
        data.extend_from_slice(&(field.len() as u16).to_le_bytes());
        data.extend_from_slice(field.as_bytes());
    }
    let mut bits = [0_u8; MASK];
    for message in &s.asst_tail {
        let folded = message.to_lowercase();
        if let Some(mask) = mask {
            mask.add(bounds::Field::Answer, &folded);
        }
        for pos in positions(folded.as_bytes()) {
            bits[pos / 8] |= 1 << (pos % 8);
        }
    }
    data.extend_from_slice(&bits);
    data.extend_from_slice(&digest(s.doc_id, &data));
    data
}

pub(in crate::recall) struct Projected<'a> {
    pub id: i64,
    pub end: f64,
    pub canonical_id: &'a str,
    pub cwd: &'a str,
    pub title: &'a str,
    pub prompts: &'a str,
    pub conclusions: &'a str,
    pub tags: &'a str,
}

fn decode<'a>(id: i64, data: &'a [u8], literal: &str) -> Option<Projected<'a>> {
    if !(8 + 12 + MASK + 32..=MAX_BYTES).contains(&data.len()) {
        return None;
    }
    let (mut bytes, hash) = data.split_at(data.len() - 32);
    if digest(id, bytes) != hash {
        return None;
    }
    let end = f64::from_le_bytes(bytes[..8].try_into().ok()?);
    bytes = &bytes[8..];
    let mut next = || {
        let (size, rest) = bytes.split_at_checked(2)?;
        let (field, rest) =
            rest.split_at_checked(u16::from_le_bytes(size.try_into().ok()?) as usize)?;
        bytes = rest;
        std::str::from_utf8(field).ok()
    };
    let s = Projected {
        id,
        end,
        canonical_id: next()?,
        cwd: next()?,
        title: next()?,
        prompts: next()?,
        conclusions: next()?,
        tags: next()?,
    };
    if bytes.len() != MASK || !end.is_finite() {
        return None;
    }
    if !literal.is_empty()
        && positions(literal.as_bytes())
            .take(48)
            .all(|p| bytes[p / 8] & (1 << (p % 8)) != 0)
        && !s.prompts.contains(literal)
        && !s.conclusions.contains(literal)
    {
        return None;
    }
    Some(s)
}

/// Audit the text, excluding binary lengths, mask and digest. Even a damaged
/// or orphaned row must not hide its remaining plaintext from lint.
pub(crate) fn projection_audit_text(id: i64, data: &[u8]) -> std::borrow::Cow<'_, str> {
    let Some(s) = decode(id, data, "") else {
        return String::from_utf8_lossy(data);
    };
    [
        s.canonical_id,
        s.cwd,
        s.title,
        s.prompts,
        s.conclusions,
        s.tags,
    ]
    .join("\n")
    .into()
}

#[cfg(test)]
fn encode_for_index(s: &StoredSession) -> Vec<u8> {
    encode_checked(s, None)
}
fn encode_checked(s: &StoredSession, mask: Option<&bounds::Mask>) -> Vec<u8> {
    let data = encode_with_mask(s, mask);
    // Joining separate messages or folding a product name to lowercase
    // can form a credential pattern that the original never contained.
    // Audit the exact derived text before persisting it. As for oversized
    // rows, an empty entry makes ranking read the original session.
    if !data.is_empty()
        && !crate::redact::Redactor::scan(&projection_audit_text(s.doc_id, &data)).is_empty()
    {
        return Vec::new();
    }
    data
}

fn ensure_projection(tx: &Connection) -> Result<()> {
    // The rowid B-tree contains message samples and metadata. A narrow
    // covering index lets the FTS join validate even sparse, non-contiguous
    // session IDs without pulling those large records into the page cache.
    tx.execute_batch("CREATE INDEX IF NOT EXISTS idx_sessions_lookup ON sessions(doc_id)")?;
    if !available(tx) {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS search_projection_v1 (
            doc_id INTEGER PRIMARY KEY, data BLOB NOT NULL
        );
        DELETE FROM search_projection_v1;
        CREATE TRIGGER IF NOT EXISTS engram_rank_i AFTER INSERT ON sessions BEGIN
            DELETE FROM search_projection_v1 WHERE doc_id = NEW.doc_id;
        END;
        CREATE TRIGGER IF NOT EXISTS engram_rank_d AFTER DELETE ON sessions BEGIN
            DELETE FROM search_projection_v1 WHERE doc_id = OLD.doc_id;
        END;
        CREATE TRIGGER IF NOT EXISTS engram_rank_u AFTER UPDATE ON sessions BEGIN
            DELETE FROM search_projection_v1 WHERE doc_id IN (OLD.doc_id, NEW.doc_id);
        END;",
        )?;
    }
    Ok(())
}

// New archives need every validated row for the wiki anyway. Write the
// projection in doc_id order to avoid splitting pages on descending inserts.
// Drop each batch's assistant previews and restore the original view order.
pub(crate) fn project_new_archive(
    db: &Database,
    winners: Vec<SessionUpsertEntry>,
) -> Result<Vec<StoredSession>> {
    let mut sessions = Vec::with_capacity(winners.len());
    project(db, winners.len(), Some(&mut sessions), winners)?;
    sessions.sort_unstable_by(|a, b| {
        b.end
            .partial_cmp(&a.end)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.canonical_id.cmp(&b.canonical_id))
    });
    Ok(sessions)
}

pub(crate) fn refresh_search_projection(db: &Database, count: usize) -> Result<()> {
    if count >= MIN_PROJECTION_SESSIONS {
        // Re-read any rows invalidated by final tag or page assignments.
        project(db, count, None, Vec::new())?;
    }
    Ok(())
}

/// A user upgrading an unchanged archive should benefit from the index
/// after a regular build. Do not scan the table on subsequent clean builds.
pub(crate) fn backfill_search_projection(db: &Database, count: usize) -> Result<()> {
    if count >= MIN_PROJECTION_SESSIONS
        && (!available(&db.conn)
            || (count >= bounds::MIN_CANDIDATES && !bounds::available(&db.conn)))
    {
        project(db, count, None, Vec::new())?;
    }
    Ok(())
}

// A normal sample has at most four messages. At 1200 characters,
// session_samples may append a three-byte clipping suffix.
fn standard_preview(messages: &[String]) -> bool {
    messages.len() <= 4
        && messages.iter().all(|s| {
            if s.len() <= 1200 {
                return true;
            }
            match s.chars().count() {
                0..=1200 => true,
                1203 => s.ends_with("..."),
                _ => false,
            }
        })
}

fn preview_json(text: &str) -> rusqlite::Result<Vec<String>> {
    serde_json::from_str(text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(15, rusqlite::types::Type::Text, Box::new(e))
    })
}

// The invalidation triggers leave projections only for unmodified rows.
// Rebuild the group's finer windows from the actual messages, never the
// smaller projection bitmap. A row without trustworthy inputs stays unknown.
fn retained_bounds(
    tx: &Connection,
    changed: &[i64],
    mask: &bounds::Mask,
) -> Result<Vec<(i64, f64)>> {
    let (first, last) = bounds::range(changed[0]);
    let mut stmt = tx.prepare_cached(
        "SELECT s.doc_id,s.canonical_id,s.end_ts,p.data,s.asst_tail_json
         FROM sessions s JOIN search_projection_v1 p ON p.doc_id=s.doc_id
         WHERE s.doc_id BETWEEN ?1 AND ?2 ORDER BY s.doc_id",
    )?;
    let mut rows = stmt.query(params![first, last])?;
    let mut tails = Vec::new();
    while let Some(row) = rows.next()? {
        let id = row.get::<_, i64>(0)?;
        if changed.binary_search(&id).is_ok() {
            continue;
        }
        let raw = row.get_ref(4)?;
        let text = raw.as_str().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(15, raw.data_type(), Box::new(e))
        })?;
        let projection = row
            .get_ref(3)?
            .as_blob()
            .ok()
            .and_then(|data| decode(id, data, ""));
        let canonical = row.get_ref(1)?.as_str()?;
        let end = row.get::<_, f64>(2)?;
        // Limit each queued sample even if a legacy writer stored much more.
        // Still enforce the same JSON string-array validation on those rows.
        let Some(p) = projection.filter(|p| {
            text.len() <= 64 * 1024
                && p.canonical_id == canonical
                && p.end.to_bits() == end.to_bits()
        }) else {
            preview_json(text)?;
            continue;
        };
        mask.add(bounds::Field::Title, p.title);
        for field in [p.prompts, p.conclusions, p.tags] {
            mask.add(bounds::Field::Summary, field);
        }
        tails.push((id, end, text.to_owned()));
    }
    let prepared: Vec<_> = tails
        .par_iter()
        .map(|(id, end, raw)| {
            let messages = preview_json(raw)?;
            if !standard_preview(&messages) {
                return Ok(None);
            }
            for text in messages {
                mask.add(bounds::Field::Answer, &text.to_lowercase());
            }
            Ok(Some((*id, *end)))
        })
        .collect();
    Ok(prepared
        .into_iter()
        .filter_map(Result::transpose)
        .collect::<rusqlite::Result<_>>()?)
}

fn project(
    db: &Database,
    count: usize,
    mut views: Option<&mut Vec<StoredSession>>,
    winners: Vec<SessionUpsertEntry>,
) -> Result<()> {
    let tx = db.conn.unchecked_transaction()?;
    // Only the builder of a new archive owns a complete set of winners.
    // A pre-existing trigger could have rewritten even a matching ID.
    let mut reuse = !winners.is_empty()
        && tx.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND tbl_name='sessions')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
    ensure_projection(&tx)?;
    let build_bounds = count >= bounds::MIN_CANDIDATES;
    let backfill = build_bounds && !bounds::available(&tx);
    if backfill {
        // An archive may already have all the older per-row projections.
        // Rebuild from real sessions once, never on a read-only lookup.
        bounds::install(&tx)?;
    }
    let query = if reuse {
        "SELECT doc_id,canonical_id FROM sessions ORDER BY doc_id"
    } else if views.is_some() || backfill {
        "SELECT doc_id FROM sessions ORDER BY doc_id"
    } else {
        "SELECT doc_id FROM sessions
         WHERE doc_id NOT IN (SELECT doc_id FROM search_projection_v1) ORDER BY doc_id"
    };
    let mut ids = Vec::with_capacity(winners.len());
    {
        let mut select = tx.prepare(query)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            if reuse {
                let id = row.get_ref(1)?.as_str()?;
                reuse = winners
                    .get(ids.len())
                    .is_some_and(|(s, _, _)| s.canonical_id == id);
            }
            ids.push(row.get::<_, i64>(0)?);
        }
    }
    // Always take the actual SQLite rowid. Never infer it from the input
    // position or reuse an incomplete or differently ordered generation.
    reuse &= winners.len() == ids.len();
    // A final tag assignment can invalidate FTS a second time. Repair a
    // small edit only after all changes have reached both canonical tables.
    // On a large import retain the same conservative query fallback.
    let repair =
        !reuse && views.is_none() && !backfill && build_bounds && (1..=64).contains(&ids.len());
    if repair {
        crate::recall::frequencies::repair(&tx, &ids)?;
    }
    let mut input = winners.into_iter();
    {
        let mut insert =
            tx.prepare("INSERT OR REPLACE INTO search_projection_v1 VALUES (?1,?2)")?;
        for chunk in ids.chunk_by(|a, b| bounds::key(*a) == bounds::key(*b)) {
            let mask = (build_bounds && (repair || chunk.len() >= 32)).then(bounds::Mask::new);
            let mut sessions = if reuse {
                let batch: Vec<_> = input.by_ref().take(chunk.len()).collect();
                batch
                    .into_par_iter()
                    .zip_eq(chunk)
                    .map(|(winner, &id)| StoredSession::from_new_row(id, winner))
                    .collect()
            } else {
                let mut rows = Vec::with_capacity(chunk.len());
                db.visit_sessions_by_doc_ids(chunk, |s| rows.push(s))?;
                rows
            };
            let prepared: Vec<_> = sessions
                .par_iter_mut()
                .map(|s| {
                    let data = encode_checked(s, mask.as_ref());
                    let known = !data.is_empty() && (!repair || standard_preview(&s.asst_tail));
                    s.asst_tail = Vec::new();
                    (data, known)
                })
                .collect();
            if let Some(mask) = mask {
                let retained = if repair {
                    retained_bounds(&tx, chunk, &mask)?
                } else {
                    Vec::new()
                };
                let current = sessions
                    .iter()
                    .zip(&prepared)
                    .filter_map(|(s, (_, known))| known.then_some((s.doc_id, s.end)));
                mask.save(&tx, bounds::key(chunk[0]), current.chain(retained))?;
            }
            for (s, (bytes, _)) in sessions.iter().zip(prepared) {
                insert.execute(params![s.doc_id, bytes])?;
            }
            if let Some(rows) = &mut views {
                rows.append(&mut sessions);
            }
        }
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn visit(
    db: &Database,
    ids: &[i64],
    literal: &str,
    mut f: impl FnMut(Projected<'_>),
) -> Result<Vec<i64>> {
    let mut missing = Vec::new();
    let mut read = db.conn.prepare(
        "SELECT j.value,p.data FROM json_each(?1) j
        LEFT JOIN search_projection_v1 p ON p.doc_id=j.value",
    )?;
    for batch in ids.chunks(500) {
        let mut rows = read.query([serde_json::to_string(batch)?])?;
        while let Some(r) = rows.next()? {
            let id = r.get::<_, i64>(0)?;
            if let Some(s) = r
                .get_ref(1)?
                .as_blob()
                .ok()
                .and_then(|data| decode(id, data, literal))
            {
                f(s);
            } else {
                missing.push(id);
            }
        }
    }
    Ok(missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Conclusion;

    fn archive() -> Result<(tempfile::TempDir, Database)> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(dir.path())?;
        db.conn.execute_batch(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<129)
             INSERT INTO sessions SELECT n,'sid'||n,'id'||n,'a','TiTle','user','/demo',0,1.25,
              0,0,0,'file'||n,'raw.md','[]','[]','[]','[]','[]','[]','[]','hash' FROM ids;",
        )?;
        refresh_search_projection(&db, 129)?;
        Ok((dir, db))
    }

    #[test]
    fn lint_covers_projection_text_even_after_checksum_or_trigger_damage() -> Result<()> {
        let (_dir, db) = archive()?;
        let (count, leaks) = db.scan_db_for_leaks()?;
        assert!(leaks.is_empty());
        let mut s = db.load_sessions_by_doc_ids(&[1])?.remove(&1).unwrap();
        s.prompts = vec![r#"password="Fake Test Only 42!""#.to_owned()];
        let mut data = encode(&s);
        for damaged in [false, true] {
            if damaged {
                db.conn.execute_batch(
                    "DROP TRIGGER engram_rank_d; DELETE FROM sessions WHERE doc_id=1;",
                )?;
                *data.last_mut().unwrap() ^= 1;
            }
            db.conn.execute(
                "UPDATE search_projection_v1 SET data=?1 WHERE doc_id=1",
                [&data],
            )?;
            let (checked, leaks) = db.scan_db_for_leaks()?;
            assert_eq!(checked, count - usize::from(damaged));
            assert_eq!(leaks.len(), 1);
            assert_eq!(leaks[0].0, "db:search_projection_v1/1");
            assert_eq!(leaks[0].1, ["kv_en_secret×1"]);
        }
        Ok(())
    }

    #[test]
    fn fresh_winners_match_sqlite_samples_and_fall_back_on_mismatch() -> Result<()> {
        use crate::model::{Artifact, CleanSession, Turn};
        use crate::tokenizer::Tokenizer;
        let tokenizer = Tokenizer::new(&[], &[]);
        for case in ["ordered", "reversed", "partial", "trigger"] {
            let dir = tempfile::tempdir()?;
            let mut db = Database::open(dir.path())?;
            db.conn
                .execute_batch("INSERT INTO sqlite_sequence(name,seq) VALUES ('sessions', 700);")?;
            if case == "trigger" {
                db.conn.execute_batch(
                    "CREATE TRIGGER amendment AFTER INSERT ON sessions
                     BEGIN UPDATE sessions SET title='amended' WHERE doc_id=NEW.doc_id; END;",
                )?;
            }
            let mut winners: Vec<_> = (0..3)
                .map(|n| {
                    let clean = CleanSession {
                        canonical_id: format!("codex-{n}"),
                        id: format!("id-{n}"),
                        agent: "codex".into(),
                        title: format!("MiXeD 标题-{n}"),
                        title_src: "user".into(),
                        cwd: "/work/目录".into(),
                        start: 0.5,
                        end: if n == 0 { 1.0 } else { 1.25 },
                        msgs: 26,
                        raw_chars: 312,
                        tokens: 191,
                        source_path: format!("file-{n}"),
                        prompts: (0..20).map(|p| format!("请求-{n}-{p}")).collect(),
                        asst: vec!["中𠀀a".repeat(402); 6],
                        conclusions: vec![Conclusion {
                            kind: "answer".into(),
                            text: "决定".into(),
                            origin: Some(Turn::assistant(2, Some(1.25))),
                        }],
                        artifacts: vec![Artifact {
                            kind: "file".into(),
                            value: "路径".into(),
                        }],
                        tags: vec!["项目".into()],
                        entities: vec!["API".into()],
                        content_hash: format!("hash-{n}"),
                    };
                    (clean, format!("raw/{n}.md"), vec![format!("wiki/{n}.md")])
                })
                .collect();
            db.upsert_sessions(&winners, &tokenizer)?;
            match case {
                "reversed" => winners.reverse(),
                "partial" => {
                    winners.pop();
                }
                _ => {}
            }
            let views = project_new_archive(&db, winners)?;
            let mut rows = db.load_all_sessions()?;
            assert_eq!(rows.len(), 3);
            for row in &mut rows {
                assert!(row.doc_id > 700);
                let data: Vec<u8> = db.conn.query_row(
                    "SELECT data FROM search_projection_v1 WHERE doc_id=?1",
                    [row.doc_id],
                    |r| r.get(0),
                )?;
                assert!(!data.is_empty());
                assert_eq!(data, encode_for_index(row), "{case}");
                assert_eq!(row.asst_tail.len(), 4);
                assert_eq!(row.asst_tail[0], format!("{}...", "中𠀀a".repeat(400)));
                row.asst_tail.clear();
            }
            assert_eq!(views, rows, "{case}");
        }
        Ok(())
    }

    #[test]
    fn projecting_during_view_load_matches_rereading_the_final_rows() -> Result<()> {
        let (_dir, db) = archive()?;
        db.conn.execute_batch(
            "UPDATE sessions SET asst_tail_json='[\"蓝色 Assistant\"]', end_ts=(doc_id%7)*1.25;
             DELETE FROM search_projection_v1;",
        )?;
        let views = project_new_archive(&db, Vec::new())?;
        assert_eq!(views.len(), 129);
        assert!(views.iter().all(|s| s.asst_tail.is_empty()));
        let all = db.load_all_sessions()?;
        for (view, original) in views.iter().zip(&all) {
            assert_eq!(view.doc_id, original.doc_id);
            let bytes = db.conn.query_row(
                "SELECT data FROM search_projection_v1 WHERE doc_id=?1",
                [view.doc_id],
                |r| r.get::<_, Vec<u8>>(0),
            )?;
            assert_eq!(bytes, encode(original));
        }
        // The wiki pass may assign a different topic after collision checks.
        db.conn.execute(
            "UPDATE sessions SET tags_json='[\"New\"]' WHERE doc_id=2",
            [],
        )?;
        assert_eq!(visit(&db, &[2], "", |_| unreachable!())?, [2]);
        refresh_search_projection(&db, views.len())?;
        let mut seen = false;
        assert!(visit(&db, &[2], "", |s| seen = s.tags == "new")?.is_empty());
        assert!(seen);
        db.conn.execute_batch(
            "DELETE FROM search_projection_v1;
             UPDATE sessions SET artifacts_json='invalid' WHERE canonical_id='sid129'",
        )?;
        assert!(project_new_archive(&db, Vec::new()).is_err());
        let written = db
            .conn
            .query_row("SELECT count(*) FROM search_projection_v1", [], |r| {
                r.get::<_, usize>(0)
            })?;
        assert_eq!(written, 0);
        Ok(())
    }

    #[test]
    fn projection_exact_fields_boundaries_and_tail_substrings() -> Result<()> {
        let (_dir, db) = archive()?;
        let mut s = db.load_sessions_by_doc_ids(&[1])?.remove(&1).unwrap();
        s.title = "试验👩‍💻 / İΣ".to_owned();
        s.cwd = "with\0null?".to_owned();
        s.prompts = vec!["ONE ΟΣ".to_owned(), "PaSS\t。".to_owned()];
        s.conclusions = vec![
            Conclusion {
                kind: "test".to_owned(),
                text: "UnicodeΟΣ".to_owned(),
                origin: None,
            },
            Conclusion {
                kind: "test".to_owned(),
                text: "Δelta".to_owned(),
                origin: None,
            },
        ];
        s.tags = vec!["tag1".to_owned(), "TAG2".to_owned()];
        s.asst_tail = vec!["蓝色星河 Hello_World İ ΩΣ".to_owned(), "!Σẞ\0".to_owned()];
        let data = encode(&s);
        let got = decode(s.doc_id, &data, "").unwrap();
        assert_eq!(got.title, s.title.to_lowercase());
        assert_eq!(got.canonical_id, s.canonical_id);
        assert_eq!(got.cwd, s.cwd);
        assert_eq!(got.end.to_bits(), s.end.to_bits());
        assert_eq!(got.prompts, s.prompts.join("\n").to_lowercase());
        assert_eq!(got.tags, "tag1 tag2");
        assert_eq!(got.conclusions, "unicodeος\nδelta");
        // Every actual tail match must decode the full record (unless already
        // confirmed in the summary). Include 1-3 byte, NUL and Unicode queries.
        for msg in &s.asst_tail {
            let folded = msg.to_lowercase();
            let bounds: Vec<_> = folded
                .char_indices()
                .map(|(i, _)| i)
                .chain([folded.len()])
                .collect();
            for (idx, &from) in bounds.iter().enumerate() {
                for &end in &bounds[idx + 1..] {
                    let q = &folded[from..end];
                    if !got.prompts.contains(q) && !got.conclusions.contains(q) {
                        assert!(decode(s.doc_id, &data, q).is_none(), "missed {q:?}");
                    }
                }
            }
        }
        assert!(decode(1, &data, "absent 012345abc").is_some());
        s.title = "x".repeat(MAX_BYTES);
        assert!(encode(&s).is_empty());
        Ok(())
    }

    #[test]
    fn damaged_truncated_and_wrong_document_are_never_reused() -> Result<()> {
        let (_dir, db) = archive()?;
        let row = db.load_sessions_by_doc_ids(&[3])?.remove(&3).unwrap();
        let data = encode(&row);
        assert!(decode(3, &data, "").is_some());
        assert!(decode(4, &data, "").is_none());
        for i in 0..data.len() {
            assert!(decode(3, &data[..i], "").is_none());
            let mut corrupt = data.clone();
            corrupt[i] ^= 0x10;
            assert!(decode(3, &corrupt, "").is_none());
        }
        db.conn.execute_batch(
            "UPDATE search_projection_v1 SET data=x'ab' WHERE doc_id=1;
            UPDATE search_projection_v1 SET data='abc' WHERE doc_id=4;
            DELETE FROM search_projection_v1 WHERE doc_id=5;",
        )?;
        let mut seen = Vec::new();
        assert_eq!(
            visit(&db, &[1, 2, 3, 4, 5], "", |s| seen.push(s.id))?,
            [1, 4, 5]
        );
        assert_eq!(seen, [2, 3]);
        Ok(())
    }

    #[test]
    fn legacy_writes_and_trigger_loss_invalidate_every_affected_record() -> Result<()> {
        let (_dir, db) = archive()?;
        assert!(available(&db.conn));
        db.conn.execute_batch(
            "BEGIN;
            UPDATE sessions SET title='Other' WHERE doc_id=1;
            UPDATE sessions SET rowid=512 WHERE doc_id=2;
            DELETE FROM sessions WHERE doc_id=3;
            UPDATE sessions SET wiki_pages_json='[\"p\"]' WHERE doc_id=5;
            COMMIT;",
        )?;
        let mut seen = Vec::new();
        assert_eq!(
            visit(&db, &[1, 2, 3, 4, 5, 512], "", |s| seen.push(s.id))?,
            [1, 2, 3, 5, 512]
        );
        assert_eq!(seen, [4]);
        db.conn.execute_batch(
            "DROP TRIGGER engram_rank_u;
            UPDATE sessions SET title='Changed' WHERE doc_id=4;",
        )?;
        assert!(!available(&db.conn));
        refresh_search_projection(&db, 128)?;
        assert!(available(&db.conn));
        let mut titles = Vec::new();
        assert_eq!(
            visit(&db, &[1, 2, 3, 4, 5, 512], "", |s| titles
                .push(s.title.to_string()))?,
            [2, 3]
        );
        assert_eq!(titles, ["other", "changed", "title", "title"]);
        Ok(())
    }
}
