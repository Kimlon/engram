//! Opt-in local counts only. No transcript, query, project, user or timestamp.
use crate::builder::{atomic_write_durable, KbLockGuard, KbReadLock};
use crate::db::Database;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

pub(crate) const FILE: &str = "_system/feedback.json";

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Outcome {
    Useful,
    Miss,
    Irrelevant,
    Stale,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Totals {
    total: u64,
    useful: u64,
    first_try: u64,
    miss: u64,
    irrelevant: u64,
    stale: u64,
    calls: u64,
    repeated: u64,
}

impl Totals {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        let data: Self = serde_json::from_slice(bytes)
            .map_err(|_| anyhow::anyhow!("invalid feedback counters"))?;
        let sum = [data.useful, data.miss, data.irrelevant, data.stale]
            .into_iter()
            .try_fold(0u64, u64::checked_add);
        ensure!(
            sum == Some(data.total)
                && data.first_try <= data.useful
                && data.repeated <= data.total
                && data.calls >= data.total,
            "inconsistent feedback counters"
        );
        Ok(data)
    }
    fn load(root: &Path) -> Result<Self> {
        let path = root.join(FILE);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
            Ok(meta) => {
                ensure!(meta.is_file(), "feedback file must be a regular file");
                Self::parse(&fs::read(path)?)
            }
        }
    }
}

pub fn stats(root: &Path) -> Result<Totals> {
    let _reader = KbReadLock::acquire(root)?;
    Database::open_readonly(root)?.ensure_consistent_for_read(root)?;
    Totals::load(root)
}

pub fn record(root: &Path, outcome: Option<Outcome>, calls: u32, repeated: bool) -> Result<Totals> {
    ensure!(calls > 0, "calls must be positive");
    let _writer = KbLockGuard::acquire(root)?;
    Database::open_readonly(root)?.ensure_consistent_for_read(root)?;
    let mut totals = Totals::load(root)?;
    let Some(outcome) = outcome else {
        if root.join(FILE).try_exists()? {
            fs::remove_file(root.join(FILE))?
        }
        return Ok(Totals::default());
    };
    totals.calls = totals
        .calls
        .checked_add(calls.into())
        .ok_or_else(|| anyhow::anyhow!("feedback counters full"))?;
    totals.total += 1;
    totals.repeated += u64::from(repeated);
    match outcome {
        Outcome::Useful => {
            totals.useful += 1;
            totals.first_try += u64::from(calls == 1);
        }
        Outcome::Miss => totals.miss += 1,
        Outcome::Irrelevant => totals.irrelevant += 1,
        Outcome::Stale => totals.stale += 1,
    }
    atomic_write_durable(&root.join(FILE), &serde_json::to_string_pretty(&totals)?)?;
    Ok(totals)
}
