//! Archive-local privacy rules. A new policy is published with a clean staged
//! database. It never edits a client log or an external export.
use crate::bindings::{directory, Bindings};
use crate::builder::{atomic_write_durable, run_locked, BuildOptions, KbLockGuard, KbReadLock};
use crate::config::{workspace_root, Config};
use crate::db::{Database, DirtyFileUpdate};
use crate::redact::Redactor;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::Path;

pub(crate) const FILE: &str = "_system/privacy.json";
pub(crate) const ARCHIVE_BACKUPS: [&str; 4] = [
    "_system/engram.db.bak",
    "_system/engram.db.bak-shm",
    "_system/engram.db.bak-wal",
    "_system/engram.db.bak-journal",
];
const FINGERPRINT: &str = "privacy_v1";
const HISTORY: &str = "private_session_fingerprints_v1";

fn digest(id: &str) -> String {
    format!("{:x}", Sha256::digest(id.as_bytes()))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    agents: BTreeSet<String>,
    projects: BTreeSet<String>,
    paths: BTreeSet<String>,
    forgotten: BTreeSet<String>,
}

pub enum Selector {
    Agent(String),
    Project(String),
    Path(String),
    Session(String),
}

#[derive(Serialize)]
pub struct Receipt {
    pub applied: bool,
    pub affected_sessions: usize,
    pub sessions_after: Option<usize>,
}

fn safe(input: &str) -> bool {
    !input.trim().is_empty()
        && !input.chars().any(char::is_control)
        && Redactor::scan(input).is_empty()
}

fn inside(roots: &BTreeSet<String>, path: &str) -> bool {
    !roots.is_empty()
        && workspace_root(path).is_some_and(|p| roots.iter().any(|r| p.starts_with(r)))
}

impl Policy {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        let p: Self =
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid privacy rules"))?;
        ensure!(
            p.paths
                .iter()
                .chain(&p.projects)
                .all(|s| safe(s) && workspace_root(s).as_ref() == Some(s))
                && p.agents
                    .iter()
                    .all(|a| safe(a) && a == &a.to_ascii_lowercase())
                && p.forgotten.iter().all(|v| v.len() == 64
                    && v.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())),
            "invalid privacy rule"
        );
        Ok(p)
    }
    pub(crate) fn load(root: &Path) -> Result<Self> {
        let path = root.join(FILE);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
            Ok(meta) => {
                ensure!(meta.is_file(), "privacy rules must be a regular file");
                Self::parse(&fs::read(path)?)
            }
        }
    }
    pub(crate) fn active(&self) -> bool {
        self != &Self::default()
    }
    fn fingerprint(&self) -> Result<String> {
        Ok(digest(&serde_json::to_string(self)?))
    }
    pub(crate) fn verify(&self, db: &Database) -> Result<()> {
        let expected = db.get_meta(FINGERPRINT)?;
        ensure!(
            if self.active() {
                expected.as_deref() == Some(&self.fingerprint()?)
            } else {
                expected.is_none()
            },
            "privacy rules missing or inconsistent; restore the matching archive before use"
        );
        Ok(())
    }
    pub(crate) fn project(&self, cwd: &str) -> bool {
        inside(&self.projects, cwd)
    }
    fn erased(&self, id: &str) -> bool {
        !self.forgotten.is_empty() && self.forgotten.contains(&digest(id))
    }
    fn matches(
        &self,
        id: &str,
        agent: &str,
        path: &str,
        cwd: &str,
        bindings: Option<&Bindings>,
    ) -> bool {
        self.erased(id)
            || self.agents.contains(&agent.to_ascii_lowercase())
            || inside(&self.paths, path)
            || self.project(cwd)
            || bindings
                .and_then(|b| b.get(id))
                .is_some_and(|p| self.project(p))
    }

    /// First collect identities across all dirty sources, then suppress every copy.
    /// Incremental reads remember excluded identities even when a newly imported
    /// duplicate has no workspace. A full build recomputes these from scratch.
    pub(crate) fn filter(
        &self,
        root: &Path,
        db: &Database,
        updates: &mut [DirtyFileUpdate],
        known: Option<&HashSet<String>>,
    ) -> Result<Hidden> {
        let mut hidden = Hidden::default();
        if !self.active() {
            return Ok(hidden);
        }
        if let Some(saved) = db.get_meta(HISTORY)? {
            hidden.hashes = serde_json::from_str(&saved)?;
        }
        if let Some(ids) = known {
            hidden.ids.extend(ids.iter().cloned());
            hidden.hashes.extend(ids.iter().map(|id| digest(id)));
        }
        let bindings = if !self.projects.is_empty() && root.join("_system/engram.db").is_file() {
            Some(Bindings::load(&Database::open_readonly(root)?)?)
        } else {
            None
        };
        for row in updates.iter().flat_map(|u| &u.rows) {
            if self.matches(
                &row.canonical_id,
                &row.agent,
                &row.source_path,
                &row.cwd,
                bindings.as_ref(),
            ) {
                hidden.hashes.insert(digest(&row.canonical_id));
            }
        }
        for u in updates {
            u.rows.retain(|row| {
                if !hidden.hashes.contains(&digest(&row.canonical_id)) {
                    return true;
                }
                hidden.ids.insert(row.canonical_id.clone());
                false
            });
            u.excluded_ids.retain(|id| !self.erased(id));
            if u.rows.is_empty() {
                u.cursor = None;
            }
        }
        Ok(hidden)
    }

    pub(crate) fn stamp(&self, db: &Database, hidden: &Hidden) -> Result<()> {
        if self.active() {
            db.set_meta(FINGERPRINT, &self.fingerprint()?)?;
            db.set_meta(HISTORY, &serde_json::to_string(&hidden.hashes)?)?;
        }
        Ok(())
    }

    pub(crate) fn publish(&self, root: &Path, hidden: &HashSet<String>) -> Result<()> {
        // The caller holds the exclusive lock and build.intent protects recovery.
        atomic_write_durable(&root.join(FILE), &serde_json::to_string_pretty(self)?)?;
        let db = Database::open_readonly(root)?;
        let mut bindings = Bindings::load(&db)?;
        bindings.remove_forgotten(&db, |id| self.erased(id))?;
        crate::memory::purge_sources(root, hidden)?;
        for file in ARCHIVE_BACKUPS {
            let path = root.join(file);
            match fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Hidden {
    pub ids: HashSet<String>,
    hashes: BTreeSet<String>,
}

pub fn list(root: &Path) -> Result<Policy> {
    let _lock = KbReadLock::acquire(root)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    Policy::load(root)
}

/// Only an exact canonical identity is eligible for permanent forgetting.
/// Exclusions may be lifted; lifting a scope never undoes an explicit forget.
pub fn edit(
    cfg: &Config,
    root: &Path,
    selector: Selector,
    include: bool,
    apply: bool,
) -> Result<Receipt> {
    let _reader = if apply {
        None
    } else {
        Some(KbReadLock::acquire(root)?)
    };
    let writer = if apply {
        Some(KbLockGuard::acquire(root)?)
    } else {
        None
    };
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let mut policy = Policy::load(root)?;
    let (set, value) = match selector {
        Selector::Agent(s) => {
            let agent = s.trim().to_ascii_lowercase();
            ensure!(safe(&agent), "invalid agent");
            (&mut policy.agents, agent)
        }
        Selector::Project(s) => (
            &mut policy.projects,
            workspace_root(&directory(cfg, &s)?).context("invalid project")?,
        ),
        Selector::Path(s) => {
            let p = crate::config::abs_path(&crate::config::expand_tilde(&s));
            ensure!(safe(&s), "invalid path");
            (
                &mut policy.paths,
                workspace_root(p.to_str().context("invalid path")?)
                    .context("invalid source path")?,
            )
        }
        Selector::Session(id) => {
            ensure!(
                !include
                    && safe(&id)
                    && db
                        .conn
                        .prepare("SELECT 1 FROM sessions WHERE canonical_id=?1")?
                        .exists([&id])?,
                "forget requires the full canonical ID of an archived session"
            );
            (&mut policy.forgotten, digest(&id))
        }
    };
    if include {
        ensure!(set.remove(&value), "no such exclusion")
    } else {
        ensure!(set.insert(value), "rule already active")
    }
    Policy::parse(&serde_json::to_vec(&policy)?)?;
    let bindings = Bindings::load(&db)?;
    let mut affected = HashSet::new();
    if !include {
        let mut stmt = db
            .conn
            .prepare("SELECT canonical_id,agent,source_path,cwd FROM source_records")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            if policy.matches(
                &id,
                &row.get::<_, String>(1)?,
                &row.get::<_, String>(2)?,
                &row.get::<_, String>(3)?,
                Some(&bindings),
            ) {
                affected.insert(id);
            }
        }
    }
    let active = db.load_all_canonical_ids_in_sessions()?;
    let affected_sessions = active.iter().filter(|id| affected.contains(*id)).count();
    drop(db);
    let sessions_after = if let Some(guard) = writer {
        let opts = BuildOptions {
            force: true,
            quiet: true,
            allow_prune: false,
        };
        Some(run_locked(cfg, root, &opts, &guard, Some((&policy, &affected)))?.sessions_total)
    } else {
        None
    };
    Ok(Receipt {
        applied: apply,
        affected_sessions,
        sessions_after,
    })
}
