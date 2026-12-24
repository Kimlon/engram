//! User-confirmed, project-scoped memory. Only explicit edits persist.
//! Conflicts, expiry and verification are recomputed from the current snapshot.
use crate::bindings::{directory, Bindings};
use crate::builder::{atomic_write_durable, KbLockGuard, KbReadLock};
use crate::config::Config;
use crate::db::{Database, SourceRecordRow};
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

mod enforcement;
mod health;
pub use enforcement::{Enforcement, EnforcementKind, EnforcementState};
pub use health::health;

const FILE: &str = "_system/memory.json";
const VERSION: u32 = 1;
const LIFECYCLE_VERSION: u32 = 2;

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

/// A review cue only. Never infer an expiry or a failed check from it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum DecayType {
    Reality,
    Decision,
    Dependency,
    Relevance,
    #[default]
    Unknown,
}

impl DecayType {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Reality => "reality",
            Self::Decision => "decision",
            Self::Dependency => "dependency",
            Self::Relevance => "relevance",
            Self::Unknown => "unknown",
        }
    }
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

impl Source {
    pub(crate) fn in_project(
        &self,
        cfg: &Config,
        db: &Database,
        bindings: &Bindings,
        project: &str,
    ) -> Result<Option<SourceRecordRow>> {
        // The effective directory can have come from another copy of this
        // session, or from a later workspace binding. Never use prefix lookup.
        let cwd: Option<String> = db
            .conn
            .query_row(
                "SELECT cwd FROM sessions WHERE canonical_id = ?1",
                [&self.session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(cwd) = cwd else {
            return Ok(None);
        };
        let current = bindings.get(&self.session_id).unwrap_or(&cwd);
        if !workspace_matches(cfg, project, current) {
            return Ok(None);
        }
        db.load_winning_source_record(&self.session_id)
    }
}

pub struct Draft {
    pub key: String,
    pub kind: Kind,
    pub text: String,
    pub source: Option<Source>,
    pub expires: Option<NaiveDate>,
    pub check: Option<Check>,
    pub decay_type: DecayType,
}

pub enum Action {
    Add(Draft),
    Replace(String, Draft),
    Revoke(String),
    Confirm(String),
    Enforce {
        id: String,
        kind: EnforcementKind,
        target: String,
        symbol: Option<String>,
    },
    Unenforce(String),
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decay_type: Option<DecayType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforcement: Option<Enforcement>,
    // A file can change independently of the archive. Never trust or save
    // a previous inspection, even when a user reconfirms the memory.
    #[serde(skip)]
    pub enforcement_state: Option<EnforcementState>,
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
        if let Some(binding) = &self.enforcement {
            self.require_constraint()?;
            binding.validate()?;
        }
        Ok(())
    }

    fn require_constraint(&self) -> Result<()> {
        ensure!(
            matches!(self.kind, Kind::Rule | Kind::Pitfall),
            "only a rule or pitfall can be marked as enforced"
        );
        Ok(())
    }

    fn inspect_enforcement(&mut self) {
        if self.status == Status::Active {
            self.enforcement_state = self.enforcement.as_ref().map(|e| e.state(&self.cwd));
        }
    }

    pub(crate) fn folded(&self) -> bool {
        self.status == Status::Active && self.enforcement_state == Some(EnforcementState::Unchanged)
    }

    pub(crate) fn review_hint(&self) -> Option<&'static str> {
        match self.enforcement_state {
            Some(EnforcementState::Changed) => Some("约束目标已变化，请复核"),
            Some(EnforcementState::Missing) => Some("约束目标缺失，请复核"),
            Some(EnforcementState::Unavailable) => Some("约束目标无法读取，请复核"),
            _ if self.decay_type == Some(DecayType::Dependency)
                && self.check.is_none()
                && self.expires.is_none() =>
            {
                Some("未设核实条件或期限，请复核依赖")
            }
            _ => None,
        }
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
        let reference = source.reference.parse::<Reference>()?;
        Ok(source
            .in_project(cfg, db, bindings, &self.cwd)?
            .is_some_and(|rec| reference.valid_for(&rec)))
    }

    fn check_valid(&self, cfg: &Config) -> bool {
        self.check
            .as_ref()
            .is_none_or(|check| check.verify(cfg, &self.cwd) == Some(true))
    }

    fn resolve_status(
        &mut self,
        cfg: &Config,
        db: &Database,
        bindings: &Bindings,
        today: NaiveDate,
        conflict: bool,
    ) -> Result<()> {
        if self.status == Status::Active {
            if !self.current(today) {
                self.status = Status::Expired;
            } else if conflict {
                self.status = Status::Conflict;
            } else if !self.source_valid(cfg, db, bindings)? || !self.check_valid(cfg) {
                self.status = Status::Pending;
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Store {
    version: u32,
    entries: Vec<Record>,
}

impl Store {
    fn required_version(&self) -> u32 {
        if self
            .entries
            .iter()
            .any(|r| r.decay_type.is_some() || r.enforcement.is_some())
        {
            LIFECYCLE_VERSION
        } else {
            VERSION
        }
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        let data: Self =
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid {FILE}"))?;
        ensure!(
            data.version == data.required_version(),
            "unsupported or inconsistent {FILE} version"
        );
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

    fn save(&mut self, root: &Path) -> Result<()> {
        self.version = self.required_version();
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
            decay_type: (draft.decay_type != DecayType::Unknown).then_some(draft.decay_type),
            enforcement: None,
            enforcement_state: None,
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

/// Archive-wide maintenance must not run Git or print private memory text,
/// paths or sources. Review notices do not imply a damaged archive.
pub(crate) fn review(bytes: &[u8]) -> Result<Vec<crate::model::LintIssue>> {
    let today = Local::now().date_naive();
    let mut issues = Vec::new();
    for mut record in Store::parse(bytes)?.entries {
        if record.status != Status::Active {
            continue;
        }
        let hint = if record.current(today) {
            record.inspect_enforcement();
            record.review_hint()
        } else {
            Some("已过期，请复核")
        };
        if let Some(hint) = hint {
            let decay = record.decay_type.unwrap_or_default().label();
            issues.push(crate::model::LintIssue {
                file: FILE.into(),
                severity: "review".into(),
                message: format!("{} · {decay} · {hint}", record.id),
            });
        }
    }
    Ok(issues)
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

// The caller holds the snapshot lock. Excluding already saved suggestions
// does not require executing the local checks or sorting by edit time.
pub(crate) fn entries_in(cfg: &Config, root: &Path, scope: &str) -> Result<Vec<Record>> {
    let mut records = Store::load(root)?.entries;
    records.retain(|r| workspace_matches(cfg, scope, &r.cwd));
    Ok(records)
}

/// Include historical entries for audit, but only Active records can be
/// applied. Aliases may explicitly aggregate multiple project roots.
pub fn list(cfg: &Config, root: &Path, cwd: &str) -> Result<Vec<Record>> {
    let scope = scope(cfg, cwd)?;
    let lock = KbReadLock::acquire(root)?;
    let db = Database::open_snapshot(root, &lock)?;
    db.ensure_consistent_for_read(root)?;
    let mut records = entries_in(cfg, root, &scope)?;
    if records.is_empty() {
        return Ok(records);
    }
    let bindings = Bindings::load(&db)?;
    resolve_statuses(cfg, &db, &bindings, &mut records)?;
    records.sort_by_key(|r| {
        let historical = matches!(
            r.status,
            Status::Expired | Status::Superseded | Status::Revoked
        );
        (historical, std::cmp::Reverse(r.updated_at))
    });
    Ok(records)
}

pub(crate) fn resolve_statuses(
    cfg: &Config,
    db: &Database,
    bindings: &Bindings,
    records: &mut [Record],
) -> Result<()> {
    let today = Local::now().date_naive();
    let mut groups = HashMap::<_, usize>::new();
    let group = |r: &Record| (r.cwd.clone(), r.key.to_ascii_lowercase());
    for record in records.iter() {
        if record.current(today) {
            *groups.entry(group(record)).or_default() += 1;
        }
    }
    for record in records {
        let conflict = groups.get(&group(record)).is_some_and(|&count| count > 1);
        record.resolve_status(cfg, db, bindings, today, conflict)?;
        record.inspect_enforcement();
    }
    Ok(())
}

pub fn change(cfg: &Config, root: &Path, cwd: &str, action: Action) -> Result<Record> {
    let cwd = directory(cfg, cwd)?;
    let _lock = KbLockGuard::acquire(root)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let mut store = Store::load(root)?;
    let now = Utc::now();
    let today = now.with_timezone(&Local).date_naive();
    let mut result = match action {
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
            record.decay_type = None;
            record.enforcement = None;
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
        Action::Enforce { ref id, .. } | Action::Unenforce(ref id) => {
            let index = store.index(&cwd, id)?;
            let mut record = store.entries[index].clone();
            record.require_constraint()?;
            ensure!(
                record.status == Status::Active,
                "memory is no longer current"
            );
            let conflict = store.entries.iter().any(|other| {
                other.id != record.id && other.same_key(&record) && other.current(today)
            });
            record.resolve_status(cfg, &db, &Bindings::load(&db)?, today, conflict)?;
            record.enforcement = if let Action::Enforce {
                kind,
                target,
                symbol,
                ..
            } = action
            {
                ensure!(
                    record.status == Status::Active,
                    "only a verified active memory can be marked as enforced"
                );
                Some(Enforcement::capture(&cwd, kind, target, symbol)?)
            } else {
                ensure!(
                    record.enforcement.is_some(),
                    "memory has no enforcement target"
                );
                None
            };
            // Removing a pointer is allowed even if a condition stopped
            // holding. Never persist the derived status or resolve a conflict.
            record.updated_at = now.max(record.updated_at);
            store.entries[index].updated_at = record.updated_at;
            store.entries[index]
                .enforcement
                .clone_from(&record.enforcement);
            record
        }
        Action::Add(draft) => store.insert(cfg, &db, cwd, None, draft, now)?,
        Action::Replace(id, draft) => store.insert(cfg, &db, cwd, Some(id), draft, now)?,
    };
    store.save(root)?;
    result.inspect_enforcement();
    Ok(result)
}
