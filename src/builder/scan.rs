//! A replay plan contains byte positions, never credentials. Each log starts
//! with an independent collector. The first line introducing each value is
//! enough to reconstruct the same set, including cross-file references.
use super::{collect_line, Database, JsonlCursor, Redactor, REDACT_RULES_VERSION};
use crate::adapters;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek};

const META: &str = "jsonl_secret_replay_v1";
pub(super) const MIN_BYTES: u64 = 64 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Plan {
    through: u64,
    lines: Vec<u64>,
    digest: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Plans(BTreeMap<String, Plan>);

fn key(path: &str) -> String {
    hex::encode(Sha256::digest(path.as_bytes()))
}

impl Plans {
    pub(super) fn load(db: &Database) -> Result<Self> {
        // These hints are disposable. A missing or damaged cache means rescan.
        Ok(db
            .get_meta(META)?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default())
    }

    pub(super) fn get(&self, path: &str) -> Option<&Plan> {
        if self.0.is_empty() {
            return None;
        }
        self.0.get(&key(path))
    }

    pub(super) fn update(&mut self, path: &str, next: Option<Plan>) {
        if let Some(plan) = next {
            self.0.insert(key(path), plan);
        } else if !self.0.is_empty() {
            self.0.remove(&key(path));
        }
    }

    pub(super) fn save(&self, db: &Database) -> Result<()> {
        let encoded = serde_json::to_string(self)?;
        if db.get_meta(META)?.as_deref() != Some(&encoded) {
            db.set_meta(META, &encoded)?;
        }
        Ok(())
    }
}

pub(super) struct Log {
    pub cursor: JsonlCursor,
    pub plan: Option<Plan>,
    pub reused: u64,
}

// Bind the exact set of offsets and collector rules to the bytes. Corrupt
// offsets must not silently omit the only occurrence of a secret.
fn seal(hash: &Sha256, lines: &[u64], through: u64) -> String {
    let mut state = hash.clone();
    state.update(b"engram-jsonl-replay-3");
    state.update(REDACT_RULES_VERSION.as_bytes());
    state.update(through.to_le_bytes());
    for line in lines {
        state.update(line.to_le_bytes());
    }
    hex::encode(state.finalize())
}

pub(super) fn read(
    mut file: File,
    bound: u64,
    redactor: &mut Redactor,
    old: Option<&Plan>,
) -> Result<Log> {
    let mut plan = old.filter(|p| p.through >= MIN_BYTES && p.through <= bound);
    loop {
        let mut hash = Sha256::new();
        let mut lines = Vec::new();
        let mut end = 0;
        let mut newline = false;
        let mut valid = plan.is_none();
        let mut reused = 0;
        let mut local = Redactor::new();
        let result = adapters::read_bounded_lines(
            file.by_ref().take(bound),
            bound,
            adapters::MAX_JSONL_LINE_BYTES,
            |slice| {
                let start = end;
                end += slice.len() as u64;
                newline = slice.ends_with(b"\n");
                hash.update(slice);
                let skip = plan
                    .is_some_and(|p| start < p.through && p.lines.get(lines.len()) != Some(&start));
                if skip {
                    reused += slice.len() as u64;
                } else {
                    let count = local.secret_count();
                    collect_line(slice, &mut local);
                    if local.secret_count() > count {
                        lines.push(start);
                    }
                }
                if let Some(p) = plan.filter(|p| p.through == end) {
                    valid = newline && p.lines == lines && seal(&hash, &lines, end) == p.digest;
                }
            },
        );
        if plan.is_some() && (!valid || result.is_err() || end != bound) {
            // No result from a mismatched prefix may reach the global collector.
            file.rewind()?;
            plan = None;
            continue;
        }
        // Preserve any context collected before a read error. The caller
        // rejects the file and never publishes a partial snapshot or plan.
        redactor.merge_from(&local);
        result?;
        ensure!(end == bound, "source shortened during secret scan");
        let plan = (newline && end >= MIN_BYTES).then(|| Plan {
            through: end,
            digest: seal(&hash, &lines, end),
            lines,
        });
        let cursor = JsonlCursor {
            offset: end,
            prefix_sha256: hex::encode(hash.finalize()),
        };
        return Ok(Log {
            cursor,
            plan,
            reused,
        });
    }
}
