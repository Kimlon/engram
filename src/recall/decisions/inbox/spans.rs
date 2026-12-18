//! Only classify a winner's recent statements once, at build time. Persist
//! byte ranges, never quotes, project bindings, status or personal state.
//! A reader of an older archive can still do exactly the same work on demand.
use super::{
    informative, marks::digest, recent_turns, sentences, statements, Database, Kind,
    SourceRecordRow,
};
use crate::model::Turn;
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::params;

// Bump on changes to the sentence or statement classifiers, or to this encoding.
const VERSION: &str = "1";
type Span = (Kind, usize, usize);
pub(super) struct Index {
    checksum: String,
    data: String,
}

pub(super) fn classify(turn: Turn, text: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    sentences(text, |start, sentence| {
        if !informative(sentence) {
            return;
        }
        statements(turn.role, sentence, |kind, offset, part| {
            if !matches!(kind, Kind::Request | Kind::Artifact) && informative(part) {
                let at = start + offset;
                spans.push((kind, at, at + part.len()));
            }
        });
    });
    spans
}

fn checksum(messages: &[(Turn, &str)], data: &str) -> String {
    let mut fields = vec![VERSION, data];
    for (turn, text) in messages {
        fields.extend([turn.label(), text]);
    }
    digest(&fields)
}

impl Index {
    fn new(rec: &SourceRecordRow) -> Result<Self> {
        let (messages, _) = recent_turns(rec, Default::default(), None);
        let turns: Vec<_> = messages.iter().map(|&(t, s)| classify(t, s)).collect();
        let data = serde_json::to_string(&turns)?;
        Ok(Self {
            checksum: checksum(&messages, &data),
            data,
        })
    }

    // Re-read the archived text even on a hit. This also handles a source
    // replaced by an older writer, a different time window and damaged ranges.
    pub(super) fn verified(&self, messages: &[(Turn, &str)]) -> Option<Vec<Vec<Span>>> {
        if self.checksum != checksum(messages, &self.data) {
            return None;
        }
        let spans: Vec<Vec<Span>> = serde_json::from_str(&self.data).ok()?;
        (spans.len() == messages.len()
            && spans.iter().zip(messages).all(|(row, (_, text))| {
                row.iter()
                    .all(|&(_, start, end)| text.get(start..end).is_some())
            }))
        .then_some(spans)
    }
}

pub(super) fn available(db: &Database) -> Result<bool> {
    Ok(db.get_meta("inbox_spans_version")?.as_deref() == Some(VERSION)
        && db.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='inbox_spans')",
            [],
            |r| r.get::<_, bool>(0),
        )?)
}

pub(super) fn batch(db: &Database, ids: &[&str]) -> Result<Vec<Option<Index>>> {
    let mut stmt = db.conn.prepare_cached(
        "SELECT j.key, i.checksum, i.spans FROM json_each(?1) j
         CROSS JOIN inbox_spans i ON i.canonical_id=j.value",
    )?;
    let mut rows = stmt.query([serde_json::to_string(ids)?])?;
    let mut result: Vec<Option<Index>> = (0..ids.len()).map(|_| None).collect();
    while let Some(row) = rows.next()? {
        if let (Ok(checksum), Ok(data)) = (row.get(1), row.get(2)) {
            result[row.get::<_, usize>(0)?] = Some(Index { checksum, data });
        }
    }
    Ok(result)
}

/// Called only under the build lock. Backfill schema-5 archives once. The
/// winning set, not the set of dirty files, bounds subsequent incremental work.
pub(crate) fn refresh_inbox_spans<'a>(
    db: &Database,
    changed: impl Iterator<Item = &'a str>,
) -> Result<()> {
    let rebuild = !available(db)?;
    let all;
    let ids: Vec<_> = if rebuild {
        all = db.load_all_canonical_ids_in_sessions()?;
        all.iter().map(String::as_str).collect()
    } else {
        changed.collect()
    };
    if !rebuild && ids.is_empty() {
        return Ok(());
    }
    let tx = db.conn.unchecked_transaction()?;
    if rebuild {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS inbox_spans (
                canonical_id TEXT PRIMARY KEY REFERENCES sessions(canonical_id) ON DELETE CASCADE,
                checksum TEXT NOT NULL, spans TEXT NOT NULL
             ) WITHOUT ROWID;
             DELETE FROM inbox_spans;",
        )?;
    }
    {
        let mut save = tx.prepare(
            "INSERT OR REPLACE INTO inbox_spans(canonical_id,checksum,spans) VALUES (?1,?2,?3)",
        )?;
        for chunk in ids.chunks(16) {
            let mut records = Vec::new();
            db.visit_winners(chunk, |_, rec| records.push(rec))?;
            let indexes: Vec<Result<_>> = records.par_iter().map(Index::new).collect();
            for (record, index) in records.iter().zip(indexes) {
                let index = index?;
                save.execute(params![record.canonical_id, index.checksum, index.data])?;
            }
        }
    }
    if rebuild {
        db.set_meta("inbox_spans_version", VERSION)?;
    }
    tx.commit()?;
    Ok(())
}
