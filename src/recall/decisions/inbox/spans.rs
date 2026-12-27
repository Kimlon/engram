//! Only classify a winner's recent statements once, at build time. Persist
//! byte ranges, never quotes, project bindings, status or personal state.
//! A reader of an older archive can still do exactly the same work on demand.
use super::{
    informative, marks::digest, recent_turns, sentences, statements, Database, Kind,
    SourceRecordRow,
};
use crate::db::DirtyFileUpdate;
use crate::model::Turn;
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::params;
use std::collections::HashMap;

// Bump on changes to the sentence or statement classifiers, or to this encoding.
const VERSION: &str = "1";
type Span = (Kind, usize, usize);
pub(super) struct Index {
    checksum: String,
    data: String,
}

pub(super) fn classify(turn: Turn, text: &str) -> Vec<Span> {
    classify_using(turn, text, None)
}

// Shared only within a short, in-memory batch. A borrowed sentence is never
// kept past its source record. Cached offsets are relative to the sentence.
type Sentences<'a> = HashMap<(&'static str, &'a str), Vec<Span>>;

fn classify_using<'a>(
    turn: Turn,
    text: &'a str,
    mut cache: Option<&mut Sentences<'a>>,
) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    // A log line can span several sentences. Within this one role/message
    // reuse only byte-identical sentences, keeping their original span ranges
    // so that intervening statements never get copied along with them.
    let mut recent = [const { (0..0, 0..0) }; 8];
    let mut next = 0;
    sentences(text, |start, sentence| {
        for (prior, matches) in &recent {
            if prior.len() == sentence.len() && &text[prior.clone()] == sentence {
                for i in matches.clone() {
                    let (kind, begin, end) = spans[i];
                    spans.push((
                        kind,
                        start + (begin - prior.start),
                        start + (end - prior.start),
                    ));
                }
                return;
            }
        }
        let first = spans.len();
        let key = (turn.label(), sentence);
        let shared = cache.as_deref_mut().filter(|_| sentence.len() <= 512);
        if let Some(hit) = shared.as_ref().and_then(|c| c.get(&key)) {
            spans.extend(hit.iter().map(|&(kind, a, b)| (kind, start + a, start + b)));
        } else {
            if informative(sentence) {
                statements(turn.role, sentence, |kind, offset, part| {
                    if !matches!(kind, Kind::Request | Kind::Artifact)
                        && (part.len() == sentence.len() || informative(part))
                    {
                        let at = start + offset;
                        spans.push((kind, at, at + part.len()));
                    }
                });
            }
            if let Some(shared) = shared.filter(|c| c.len() < 512) {
                let offsets = spans[first..]
                    .iter()
                    .map(|&(kind, a, b)| (kind, a - start, b - start))
                    .collect();
                shared.insert(key, offsets);
            }
        }
        recent[next] = (start..start + sentence.len(), first..spans.len());
        next = (next + 1) % recent.len();
    });
    spans
}

fn checksum(messages: &[(Turn, &str)], data: &str) -> String {
    let mut fields = Vec::with_capacity(2 + 2 * messages.len());
    fields.extend([VERSION, data]);
    for (turn, text) in messages {
        fields.extend([turn.label(), text]);
    }
    digest(&fields)
}

impl Index {
    fn new(rec: &SourceRecordRow, prior: Option<&Index>) -> Result<Self> {
        let (messages, _) = recent_turns(rec, Default::default(), None);
        Self::build(&messages, prior)
    }

    fn build(messages: &[(Turn, &str)], prior: Option<&Index>) -> Result<Self> {
        Self::build_using(messages, prior, None)
    }

    fn build_using<'a>(
        messages: &[(Turn, &'a str)],
        prior: Option<&Index>,
        mut cache: Option<&mut Sentences<'a>>,
    ) -> Result<Self> {
        // An append can also evict earlier messages from the recent window.
        // Reuse only a verified prefix of the new winner's actual messages.
        let mut turns = prior
            .and_then(|index| index.verified_prefix(messages))
            .unwrap_or_default();
        turns.extend(
            messages[turns.len()..]
                .iter()
                .map(|&(t, s)| classify_using(t, s, cache.as_deref_mut())),
        );
        let mut data = serde_json::to_string(&turns)?;
        data.shrink_to_fit();
        Ok(Self {
            checksum: checksum(messages, &data),
            data,
        })
    }

    // Re-read the archived text even on a hit. This also handles a source
    // replaced by an older writer, a different time window and damaged ranges.
    pub(super) fn verified(&self, messages: &[(Turn, &str)]) -> Option<Vec<Vec<Span>>> {
        self.verified_prefix(messages)
            .filter(|spans| spans.len() == messages.len())
    }

    fn verified_prefix(&self, messages: &[(Turn, &str)]) -> Option<Vec<Vec<Span>>> {
        let spans: Vec<Vec<Span>> = serde_json::from_str(&self.data).ok()?;
        let prefix = messages.get(..spans.len())?;
        (self.checksum == checksum(prefix, &self.data)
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

pub(crate) struct Pending<'a> {
    record: &'a SourceRecordRow,
    index: Option<Index>,
}

// Overlap classification with the initial database writes. Shrink batches
// for longer records and cap retained indexes at 4 MiB. Unprepared records
// (including failures) go through the ordinary fallible path after commit.
pub(crate) fn prepare_inbox_spans(inserted: &[DirtyFileUpdate]) -> Vec<Pending<'_>> {
    let count = inserted.iter().map(|file| file.rows.len()).sum();
    let mut rows = Vec::with_capacity(count);
    rows.extend(
        inserted
            .iter()
            .flat_map(|file| &file.rows)
            .map(|record| Pending {
                record,
                index: None,
            }),
    );
    if rows.len() >= 32 {
        let mut left = 4 * 1024 * 1024usize;
        // One long transcript should not disable sentence sharing for
        // hundreds of adjacent short records.
        'prepare: for mut group in rows.chunks_mut(512) {
            while !group.is_empty() {
                let until_long = group.iter().position(|r| r.record.raw_chars > 8192);
                let size = until_long.unwrap_or(group.len()).max(16).min(group.len());
                let (batch, rest) = group.split_at_mut(size);
                group = rest;
                // Leave at least eight independent pieces of work. A single
                // long transcript must never hold up a group of short ones.
                let grain = if batch.len() < 32 {
                    1
                } else {
                    (batch.len() / 8).min(32)
                };
                batch.par_chunks_mut(grain).for_each(|part| {
                    let mut cache = (grain > 1).then(Sentences::new);
                    for row in part {
                        if row.record.raw_chars <= 128 * 1024 {
                            let (messages, _) = recent_turns(row.record, Default::default(), None);
                            row.index = Index::build_using(&messages, None, cache.as_mut()).ok();
                        }
                    }
                });
                for row in batch {
                    if let Some(index) = &row.index {
                        let bytes = index.data.capacity() + index.checksum.capacity();
                        if bytes > left {
                            row.index = None;
                            left = 0;
                        } else {
                            left -= bytes;
                        }
                    }
                }
                if left == 0 {
                    break 'prepare;
                }
            }
        }
    }
    rows
}

/// Only for a newly created database. Match both committed keys against
/// the exact source rows just written, not the merged session summaries.
/// If even one winner is missing, read all winners through the usual path.
fn inserted_winners<'a>(
    db: &Database,
    mut inserted: Vec<Pending<'a>>,
) -> Result<Option<Vec<Pending<'a>>>> {
    if inserted.is_empty() {
        return Ok(None);
    }
    let sources: HashMap<_, _> = inserted
        .iter()
        .enumerate()
        .map(|(pos, row)| {
            let source = row.record;
            (
                (source.canonical_id.as_str(), source.source_path.as_str()),
                pos,
            )
        })
        .collect();
    let mut stmt = db
        .conn
        .prepare("SELECT canonical_id, source_path FROM sessions ORDER BY canonical_id")?;
    let mut rows = stmt.query([])?;
    let mut winners = Vec::new();
    while let Some(row) = rows.next()? {
        let key = (row.get_ref(0)?.as_str()?, row.get_ref(1)?.as_str()?);
        let Some(&pos) = sources.get(&key) else {
            return Ok(None);
        };
        let source = &mut inserted[pos];
        winners.push(Pending {
            record: source.record,
            index: source.index.take(),
        });
    }
    Ok(Some(winners))
}

/// Called only under the build lock. Backfill schema-5 archives once. The
/// winning set, not the set of dirty files, bounds subsequent incremental work.
pub(crate) fn refresh_inbox_spans<'a>(
    db: &Database,
    changed: impl Iterator<Item = &'a str>,
    inserted: Vec<Pending<'_>>,
) -> Result<()> {
    let rebuild = !available(db)?;
    let winners = if rebuild {
        inserted_winners(db, inserted)?
    } else {
        None
    };
    let all;
    let ids: Vec<_> = if winners.is_some() {
        Vec::new()
    } else if rebuild {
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
        let mut write = |records: &mut [Pending<'_>]| -> Result<()> {
            if records.iter().any(|r| r.index.is_none()) {
                let prior = if rebuild {
                    Vec::new()
                } else {
                    let ids: Vec<_> = records
                        .iter()
                        .map(|r| r.record.canonical_id.as_str())
                        .collect();
                    batch(db, &ids)?
                };
                records
                    .par_iter_mut()
                    .enumerate()
                    .try_for_each(|(i, row)| -> Result<()> {
                        if row.index.is_none() {
                            row.index = Some(Index::new(
                                row.record,
                                prior.get(i).and_then(Option::as_ref),
                            )?);
                        }
                        Ok(())
                    })?;
            }
            for row in records {
                let index = row.index.take().expect("classified winner");
                save.execute(params![row.record.canonical_id, index.checksum, index.data])?;
            }
            Ok(())
        };
        if let Some(mut winners) = winners {
            for records in winners.chunks_mut(16) {
                write(records)?;
            }
        } else {
            for chunk in ids.chunks(16) {
                let mut records = Vec::with_capacity(chunk.len());
                db.visit_winners(chunk, |_, rec| records.push(rec))?;
                let mut rows: Vec<_> = records
                    .iter()
                    .map(|record| Pending {
                        record,
                        index: None,
                    })
                    .collect();
                write(&mut rows)?;
            }
        }
    }
    if rebuild {
        db.set_meta("inbox_spans_version", VERSION)?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_sentences_keep_roles_offsets_and_eviction_independent() -> Result<()> {
        let a = Turn::assistant(0, None);
        let u = Turn::prompt(0, None);
        let text = "最终决定改用 SQLite 已经实现，单元测试通过，仍需验证部署。";
        assert_ne!(classify(a, text), classify(u, text));
        let prefixed = format!("前言。\n  {text}\n这是一条新消息。\n{text}");
        let mut cache = Sentences::new();
        for messages in [
            vec![(a, text)],
            vec![(u, text), (a, &prefixed)],
            vec![(u, &prefixed), (a, text)],
        ] {
            let expected = Index::build(&messages, None)?;
            let actual = Index::build_using(&messages, None, Some(&mut cache))?;
            assert_eq!(actual.data, expected.data);
            assert_eq!(actual.checksum, expected.checksum);
        }
        let distinct: Vec<_> = (0..520)
            .map(|n| format!("决定采用第 {n} 项修改。"))
            .collect();
        for sentence in &distinct {
            assert_eq!(
                classify_using(a, sentence, Some(&mut cache)),
                classify(a, sentence)
            );
        }
        assert_eq!(cache.len(), 512);
        Ok(())
    }

    #[test]
    fn appends_reuse_only_identical_message_prefixes() -> Result<()> {
        let a = (
            Turn::assistant(0, None),
            "决定保留增量数据库，仍需验证多语言搜索结果。",
        );
        let b = (Turn::prompt(0, None), "仍需验证磁盘空间。");
        let c = (
            Turn::assistant(1, None),
            "最终决定改用 SQLite，单元测试通过。",
        );
        let mut prior = Index::build(&[a, b], None)?;
        let appended = [a, b, c];
        assert!(prior.verified(&appended).is_none());
        assert_eq!(prior.verified_prefix(&appended).unwrap().len(), 2);
        for messages in [appended, [b, c, a], [(b.0, a.1), b, c], [(a.0, c.1), b, c]] {
            let full = Index::build(&messages, None)?;
            let reused = Index::build(&messages, Some(&prior))?;
            assert_eq!(full.data, reused.data);
            assert_eq!(full.checksum, reused.checksum);
        }
        assert!(prior.verified_prefix(&[a]).is_none());
        assert!(prior.verified_prefix(&[b, c]).is_none());
        assert!(prior.verified_prefix(&[(b.0, a.1), b, c]).is_none());
        prior.checksum.clear();
        assert!(prior.verified_prefix(&appended).is_none());
        prior.data = "invalid".to_owned();
        assert_eq!(
            Index::build(&appended, Some(&prior))?.data,
            Index::build(&appended, None)?.data
        );
        Ok(())
    }

    #[test]
    fn alternating_statements_keep_byte_offsets_and_skip_quotes() {
        let turn = Turn::assistant(0, None);
        let a = "最终决定改用 SQLite 已经实现，单元测试通过，仍需验证部署。";
        let b = "决定保留增量数据库，仍需验证多语言搜索结果。";
        assert!(!classify(turn, a).is_empty());
        assert!(!classify(turn, b).is_empty());
        let mut text = String::new();
        let mut expected = Vec::new();
        for line in [
            a, b, "🌳。", a, b, b, a, "一。", "二。", "三。", "四。", "五。", "六。", "七。",
            "八。", "九。", a, b, a,
        ] {
            text.push_str(&format!("\n> {a}\n~~~\n{b}\n~~~\n  "));
            let at = text.len();
            text.push_str(line);
            expected.extend(
                classify(turn, line)
                    .into_iter()
                    .map(|(kind, start, end)| (kind, at + start, at + end)),
            );
        }
        assert_eq!(classify(turn, &text), expected);
    }

    #[test]
    fn repeated_statements_keep_each_original_byte_offset() {
        let turn = Turn::assistant(0, None);
        let sentence = "最终决定改用 SQLite 已经实现，单元测试通过，仍需验证部署。";
        let single = classify(turn, sentence);
        assert!(!single.is_empty());
        let mut text = String::new();
        let mut expected = Vec::new();
        for gap in [
            "",
            "\n  ",
            "\r\n",
            "\n~~~\n不应包含示例\n~~~\n",
            "\n> 引述\n",
        ] {
            text.push_str(gap);
            let at = text.len();
            text.push_str(sentence);
            expected.extend(
                single
                    .iter()
                    .map(|&(kind, start, end)| (kind, at + start, at + end)),
            );
        }
        let actual = classify(turn, &text);
        assert_eq!(actual, expected);
        for ((_, start, end), &(_, a, b)) in actual.iter().zip(single.iter().cycle()) {
            assert_eq!(&text[*start..*end], &sentence[a..b]);
        }
    }
}
