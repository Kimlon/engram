//! User-confirmed, project-scoped memory. Only explicit edits persist.
//! Conflicts, expiry and verification are recomputed from the current snapshot.
use crate::bindings::{directory, Bindings};
use crate::builder::{atomic_write_durable, KbLockGuard, KbReadLock};
use crate::config::Config;
use crate::db::Database;
use crate::inspect::Check;
use crate::recall::{workspace_matches, Reference};
use crate::redact::Redactor;
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Local, NaiveDate, Utc};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

const FILE: &str = "_system/memory.json";
const VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Preference,
    Rule,
    Decision,
    Pitfall,
    Workflow,
    Background,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Active,
    Conflict,
    Pending,
    Expired,
    Superseded,
    Revoked,
    Forgotten,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub session_id: String,
    pub reference: String,
}

pub struct Draft {
    pub key: String,
    pub kind: Kind,
    pub text: String,
    pub source: Option<Source>,
    pub expires: Option<NaiveDate>,
    pub check: Option<Check>,
}

pub enum Action {
    Add(Draft),
    Replace(String, Draft),
    Revoke(String),
    Confirm(String),
    Forget(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub id: String,
    pub cwd: String,
    pub key: String,
    pub kind: Kind,
    pub text: String,
    // An accidentally deleted expiry or source must not silently turn a
    // conditional memory into an unconditional one. Require explicit nulls.
    #[serde(deserialize_with = "Option::deserialize")]
    pub source: Option<Source>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub expires: Option<NaiveDate>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub check: Option<Check>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub status: Status,
    #[serde(deserialize_with = "Option::deserialize")]
    pub superseded_by: Option<String>,
}

impl Record {
    fn validate(&self) -> Result<()> {
        ensure!(
            self.id.strip_prefix("m1-").is_some_and(|hash| {
                hash.len() == 32
                    && hash
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            }) && self.updated_at >= self.created_at
                && matches!(
                    self.status,
                    Status::Active | Status::Revoked | Status::Superseded
                )
                && (self.superseded_by.is_none() || self.status == Status::Superseded),
            "invalid memory ID, date or status"
        );
        ensure!(
            directory(&Config::default(), &self.cwd)? == self.cwd,
            "invalid memory directory"
        );
        ensure!(
            self.key.trim() == self.key
                && !self.key.is_empty()
                && !self.key.chars().any(char::is_control)
                && Redactor::scan(&self.key).is_empty(),
            "invalid or sensitive memory key"
        );
        ensure!(
            self.text.trim() == self.text
                && !self.text.is_empty()
                && !self.text.contains('\0')
                && Redactor::scan(&self.text).is_empty()
                && Redactor::scan(&format!("{}={}", self.key, self.text)).is_empty(),
            "invalid or sensitive memory text"
        );
        if let Some(source) = &self.source {
            ensure!(
                source
                    .session_id
                    .split_once(':')
                    .is_some_and(|(agent, id)| !agent.is_empty() && !id.is_empty())
                    && !source.session_id.chars().any(char::is_control)
                    && Redactor::scan(&source.session_id).is_empty()
                    && source.reference.contains('~')
                    && source.reference.trim() == source.reference
                    && source.reference.parse::<Reference>().is_ok(),
                "expected a canonical session ID and a checksummed reference"
            );
        }
        if let Some(check) = &self.check {
            check.validate()?;
        }
        Ok(())
    }

    fn same_key(&self, other: &Self) -> bool {
        self.cwd == other.cwd && self.key.eq_ignore_ascii_case(&other.key)
    }

    fn current(&self, today: NaiveDate) -> bool {
        self.status == Status::Active && self.expires.is_none_or(|date| date >= today)
    }

    fn source_valid(&self, cfg: &Config, db: &Database, bindings: &Bindings) -> Result<bool> {
        let Some(source) = &self.source else {
            return Ok(true);
        };
        // The effective directory can have come from another copy of this
        // session, or from a later workspace binding. Never use prefix lookup.
        let cwd: Option<String> = db
            .conn
            .query_row(
                "SELECT cwd FROM sessions WHERE canonical_id = ?1",
                [&source.session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(cwd) = cwd else {
            return Ok(false);
        };
        let current = bindings.get(&source.session_id).unwrap_or(&cwd);
        if !workspace_matches(cfg, &self.cwd, current) {
            return Ok(false);
        }
        let reference = source.reference.parse::<Reference>()?;
        Ok(db
            .load_winning_source_record(&source.session_id)?
            .is_some_and(|rec| reference.valid_for(&rec)))
    }

    fn check_valid(&self, cfg: &Config) -> bool {
        self.check
            .as_ref()
            .is_none_or(|check| check.verify(cfg, &self.cwd) == Some(true))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Store {
    version: u32,
    entries: Vec<Record>,
}

impl Store {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let data: Self =
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid {FILE}"))?;
        ensure!(data.version == VERSION, "unsupported {FILE} version");
        let mut ids = HashMap::new();
        for entry in &data.entries {
            entry.validate()?;
            ensure!(
                ids.insert(&entry.id, entry).is_none(),
                "duplicate ID in {FILE}"
            );
        }
        for entry in &data.entries {
            if let Some(next) = &entry.superseded_by {
                ensure!(
                    next != &entry.id && ids.get(next).is_some_and(|r| r.same_key(entry)),
                    "invalid replacement in {FILE}"
                );
            }
        }
        Ok(data)
    }

    fn load(root: &Path) -> Result<Self> {
        let path = root.join(FILE);
        match path.symlink_metadata() {
            Ok(m) => ensure!(m.is_file(), "{FILE} must be a regular file"),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(Self {
                    version: VERSION,
                    entries: Vec::new(),
                });
            }
            Err(e) => return Err(e.into()),
        }
        Self::parse(&fs::read(path)?)
    }

    fn save(&self, root: &Path) -> Result<()> {
        atomic_write_durable(&root.join(FILE), &serde_json::to_string_pretty(self)?)
    }

    fn index(&self, cwd: &str, id: &str) -> Result<usize> {
        self.entries
            .iter()
            .position(|r| r.id == id && r.cwd == cwd)
            .context("memory not found in this project")
    }

    fn forget(&mut self, ids: &HashSet<String>) {
        self.entries.retain(|r| !ids.contains(&r.id));
        for entry in &mut self.entries {
            if entry
                .superseded_by
                .as_ref()
                .is_some_and(|id| ids.contains(id))
            {
                // Do not resurrect a former decision when its replacement is forgotten.
                entry.superseded_by = None;
            }
        }
    }

    fn insert(
        &mut self,
        cfg: &Config,
        db: &Database,
        cwd: String,
        replaced: Option<String>,
        draft: Draft,
        now: DateTime<Utc>,
    ) -> Result<Record> {
        let today = now.with_timezone(&Local).date_naive();
        let mut record = Record {
            id: db
                .conn
                .query_row("SELECT 'm1-' || lower(hex(randomblob(16)))", [], |r| {
                    r.get(0)
                })?,
            cwd,
            key: draft.key.trim().to_owned(),
            kind: draft.kind,
            text: Redactor::redact_inplace(draft.text.trim()),
            source: draft.source,
            expires: draft.expires,
            check: draft.check,
            created_at: now,
            updated_at: now,
            status: Status::Active,
            superseded_by: None,
        };
        record.validate()?;
        ensure!(
            record.current(today),
            "memory expiry must be today or later"
        );
        ensure!(
            record.source_valid(cfg, db, &Bindings::load(db)?)?,
            "invalid or out-of-project memory source"
        );
        let mut conflict = false;
        if let Some(id) = replaced {
            let old = &self.entries[self.index(&record.cwd, &id)?];
            ensure!(
                old.same_key(&record) && old.status != Status::Superseded,
                "replacement requires the same key and a non-superseded entry"
            );
            self.supersede(&record, today, Some(&id));
        } else {
            for other in self
                .entries
                .iter()
                .filter(|r| r.current(today) && r.same_key(&record))
            {
                ensure!(
                    other.text != record.text,
                    "duplicate memory; use replace to update metadata"
                );
                conflict = true;
            }
        }
        self.entries.push(record.clone());
        if conflict {
            record.status = Status::Conflict;
        } else if !record.check_valid(cfg) {
            record.status = Status::Pending;
        }
        Ok(record)
    }

    fn supersede(&mut self, winner: &Record, today: NaiveDate, replaced: Option<&str>) {
        for entry in &mut self.entries {
            if entry.id != winner.id
                && entry.same_key(winner)
                && (entry.current(today) || replaced == Some(&entry.id))
            {
                entry.status = Status::Superseded;
                entry.superseded_by = Some(winner.id.clone());
                entry.updated_at = winner.updated_at.max(entry.updated_at);
            }
        }
    }
}

/// Validate the optional personal file without opening the database.
pub(crate) fn validate_store(root: &Path) -> Result<()> {
    Store::load(root).map(|_| ())
}

pub fn validate(bytes: &[u8]) -> Result<()> {
    Store::parse(bytes).map(|_| ())
}

/// The privacy operation holds the exclusive KB lock across all related files.
pub fn purge_sources(root: &Path, ids: &HashSet<String>) -> Result<usize> {
    let mut store = Store::load(root)?;
    let removed: HashSet<_> = store
        .entries
        .iter()
        .filter(|r| {
            r.source
                .as_ref()
                .is_some_and(|s| ids.contains(&s.session_id))
        })
        .map(|r| r.id.clone())
        .collect();
    if !removed.is_empty() {
        store.forget(&removed);
        store.save(root)?;
    }
    Ok(removed.len())
}

pub(crate) fn scope(cfg: &Config, cwd: &str) -> Result<String> {
    anyhow::ensure!(
        !cwd.trim().is_empty() && !cwd.chars().any(char::is_control),
        "cwd is required"
    );
    let filter = cwd.trim().trim_end_matches(['/', '\\']);
    let scope = if cfg
        .workspace_aliases
        .keys()
        .any(|k| k.eq_ignore_ascii_case(filter))
    {
        filter.to_owned()
    } else {
        directory(cfg, cwd)?
    };
    Ok(scope)
}

/// Include historical entries for audit, but only Active records can be
/// applied. Aliases may explicitly aggregate multiple project roots.
pub fn list(cfg: &Config, root: &Path, cwd: &str) -> Result<Vec<Record>> {
    let scope = scope(cfg, cwd)?;
    let _lock = KbReadLock::acquire(root)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let mut records = Store::load(root)?.entries;
    records.retain(|r| workspace_matches(cfg, &scope, &r.cwd));
    if records.is_empty() {
        return Ok(records);
    }
    let bindings = Bindings::load(&db)?;
    let today = Local::now().date_naive();
    let mut groups = HashMap::<_, usize>::new();
    let group = |r: &Record| (r.cwd.clone(), r.key.to_ascii_lowercase());
    for record in &records {
        if record.current(today) {
            *groups.entry(group(record)).or_default() += 1;
        }
    }
    for record in &mut records {
        if record.status != Status::Active {
            continue;
        }
        if !record.current(today) {
            record.status = Status::Expired;
        } else if groups[&group(record)] > 1 {
            record.status = Status::Conflict;
        } else if !record.source_valid(cfg, &db, &bindings)? || !record.check_valid(cfg) {
            record.status = Status::Pending;
        }
    }
    records.sort_by_key(|r| {
        let historical = matches!(
            r.status,
            Status::Expired | Status::Superseded | Status::Revoked
        );
        (historical, std::cmp::Reverse(r.updated_at))
    });
    Ok(records)
}

pub fn change(cfg: &Config, root: &Path, cwd: &str, action: Action) -> Result<Record> {
    let cwd = directory(cfg, cwd)?;
    let _lock = KbLockGuard::acquire(root)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let mut store = Store::load(root)?;
    let now = Utc::now();
    let today = now.with_timezone(&Local).date_naive();
    let result = match action {
        Action::Forget(id) => {
            let index = store.index(&cwd, &id)?;
            let mut record = store.entries[index].clone();
            store.forget(&HashSet::from([id]));
            record.status = Status::Forgotten;
            record.key.clear();
            record.text.clear();
            record.source = None;
            record.check = None;
            record.expires = None;
            record.superseded_by = None;
            record.updated_at = now;
            record
        }
        Action::Revoke(id) => {
            let index = store.index(&cwd, &id)?;
            let record = &mut store.entries[index];
            ensure!(
                record.status == Status::Active,
                "memory is no longer current"
            );
            record.status = Status::Revoked;
            record.updated_at = now.max(record.updated_at);
            record.clone()
        }
        Action::Confirm(id) => {
            let index = store.index(&cwd, &id)?;
            let mut record = store.entries[index].clone();
            ensure!(
                record.status != Status::Superseded && record.expires.is_none_or(|d| d >= today),
                "expired or superseded memory; use an explicit replacement"
            );
            ensure!(
                record.source_valid(cfg, &db, &Bindings::load(&db)?)? && record.check_valid(cfg),
                "memory source or local check is no longer valid"
            );
            record.status = Status::Active;
            record.updated_at = now.max(record.updated_at);
            store.supersede(&record, today, None);
            store.entries[index] = record.clone();
            record
        }
        Action::Add(draft) => store.insert(cfg, &db, cwd, None, draft, now)?,
        Action::Replace(id, draft) => store.insert(cfg, &db, cwd, Some(id), draft, now)?,
    };
    store.save(root)?;
    Ok(result)
}
