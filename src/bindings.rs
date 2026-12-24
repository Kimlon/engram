use crate::builder::{atomic_write_durable, KbLockGuard, KbReadLock};
use crate::config::{workspace_root, Config};
use crate::db::Database;
use crate::redact::Redactor;
use anyhow::{bail, ensure, Context, Result};
use serde::{de, Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

mod evidence;
mod related;
mod review;
pub use evidence::ReviewDirectory;
pub(crate) use evidence::{directory as evidence_directory, generic as generic_directory};
pub use related::{related, related_with_copies, RelatedDirectory};
pub use review::{apply_review, review, Review, ReviewItem};

const FILE: &str = "workspaces.json";
const VERSION: u32 = 1;
const GENERAL_VERSION: u32 = 2;

// Version 1 stores absolute directories (or null for the source directory).
// Reserve a non-path value only in version 2. An old client must stop rather
// than silently putting a general conversation back in its original project.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", try_from = "String")]
enum Assignment {
    General,
    #[serde(untagged)]
    Directory(String),
}

// The generic serde enum decoder also accepts {"general":null}. Only the
// exact string marker is a deliberate opt-out from the original project.
impl TryFrom<String> for Assignment {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self> {
        if value == "general" {
            return Ok(Self::General);
        }
        ensure!(normalize(&value)? == value, "invalid directory in {FILE}");
        Ok(Self::Directory(value))
    }
}

impl Assignment {
    fn effective_directory(&self) -> &str {
        match self {
            Self::Directory(path) => path,
            Self::General => "",
        }
    }
}

// Both nullable fields are required. A missing field in a damaged file must
// never be interpreted as an intentional return to the original directory.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(deserialize_with = "Option::deserialize")]
    cwd: Option<Assignment>,
    #[serde(deserialize_with = "Option::deserialize")]
    previous: Option<Assignment>,
    can_undo: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Bindings {
    version: u32,
    #[serde(deserialize_with = "unique_entries")]
    bindings: BTreeMap<String, Entry>,
}

// A normal map deserializer silently discards the earlier value for a
// duplicate ID. The next unrelated change would then overwrite that history.
fn unique_entries<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, Entry>, D::Error> {
    struct Entries;
    impl<'de> de::Visitor<'de> for Entries {
        type Value = BTreeMap<String, Entry>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("workspace bindings keyed by unique session IDs")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            while let Some((id, entry)) = map.next_entry()? {
                if entries.insert(id, entry).is_some() {
                    return Err(de::Error::custom("duplicate session ID"));
                }
            }
            Ok(entries)
        }
    }
    d.deserialize_map(Entries)
}

pub enum Change {
    Bind(String),
    General,
    Unbind,
    Undo,
}

#[derive(Debug, Serialize)]
pub struct WorkspaceRecord {
    pub session_id: String,
    pub title: String,
    pub original_cwd: String,
    pub cwd: String,
    pub bound: bool,
    pub general: bool,
    pub can_undo: bool,
    pub available: bool,
}

impl Bindings {
    /// Call while holding the archive's read or write lock.
    pub(crate) fn load(db: &Database) -> Result<Self> {
        let path = db.path.with_file_name(FILE);
        match fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(meta.is_file(), "{FILE} must be a regular file"),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(Self {
                    version: VERSION,
                    bindings: BTreeMap::new(),
                })
            }
            Err(e) => return Err(e).with_context(|| format!("cannot inspect {FILE}")),
        }
        let bytes = fs::read(path).with_context(|| format!("cannot read {FILE}"))?;
        Self::parse(&bytes)
    }

    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        let data: Self = serde_json::from_slice(bytes).map_err(|err| {
            anyhow::anyhow!(
                "invalid {FILE} at line {}, column {}",
                err.line(),
                err.column()
            )
        })?;
        ensure!(
            data.version == data.required_version(),
            "unsupported {FILE} version"
        );
        for (id, entry) in &data.bindings {
            ensure!(
                valid_id(id)
                    && entry.cwd != entry.previous
                    && (entry.can_undo || entry.previous.is_none()),
                "invalid binding or undo state in {FILE}"
            );
        }
        Ok(data)
    }

    /// Some("") is an explicit general conversation. It overrides any source
    /// directory, but cannot match any project root or path segment.
    pub fn get(&self, id: &str) -> Option<&str> {
        self.bindings
            .get(id)?
            .cwd
            .as_ref()
            .map(Assignment::effective_directory)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.bindings.iter().filter_map(|(id, entry)| {
            Some((id.as_str(), entry.cwd.as_ref()?.effective_directory()))
        })
    }

    pub(crate) fn active_ids_json(&self) -> Result<String> {
        Ok(serde_json::to_string(
            &self.iter().map(|(id, _)| id).collect::<Vec<_>>(),
        )?)
    }

    fn assign(&mut self, id: &str, next: Option<Assignment>, undo: bool) -> bool {
        if self.bindings.get(id).and_then(|entry| entry.cwd.as_ref()) == next.as_ref() {
            return false;
        }
        let old = self.bindings.remove(id).and_then(|e| e.cwd);
        if !undo || next.is_some() {
            self.bindings.insert(
                id.to_owned(),
                Entry {
                    cwd: next,
                    previous: if undo { None } else { old },
                    can_undo: !undo,
                },
            );
        }
        true
    }

    pub(crate) fn remove_forgotten(
        &mut self,
        db: &Database,
        forgotten: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let before = self.bindings.len();
        self.bindings.retain(|id, _| !forgotten(id));
        if self.bindings.len() != before {
            self.save(db)?;
        }
        Ok(())
    }

    fn required_version(&self) -> u32 {
        if self.bindings.values().any(|entry| {
            entry.cwd == Some(Assignment::General) || entry.previous == Some(Assignment::General)
        }) {
            GENERAL_VERSION
        } else {
            VERSION
        }
    }

    fn save(&mut self, db: &Database) -> Result<()> {
        self.version = self.required_version();
        atomic_write_durable(
            &db.path.with_file_name(FILE),
            &serde_json::to_string_pretty(self)?,
        )
    }

    fn record(
        &self,
        session_id: String,
        title: String,
        original_cwd: String,
        available: bool,
    ) -> WorkspaceRecord {
        let entry = self.bindings.get(&session_id);
        let manual = self.get(&session_id);
        WorkspaceRecord {
            session_id,
            title,
            cwd: manual.unwrap_or(&original_cwd).to_owned(),
            original_cwd,
            bound: manual.is_some(),
            general: manual == Some(""),
            can_undo: entry.is_some_and(|e| e.can_undo),
            available,
        }
    }
}

fn valid_id(id: &str) -> bool {
    id.trim() == id
        && !id.chars().any(char::is_control)
        && Redactor::scan(id).is_empty()
        && id
            .split_once(':')
            .is_some_and(|(agent, native)| !agent.trim().is_empty() && !native.trim().is_empty())
}

fn normalize(path: &str) -> Result<String> {
    ensure!(
        !path.chars().any(char::is_control),
        "invalid workspace directory"
    );
    let mut root = workspace_root(path)
        .context("expected an absolute directory or a single-root workspace alias")?;
    // workspace_root adds a slash for prefix comparisons. Preserve it only
    // for filesystem roots such as / and c:/ in the displayed directory.
    if root != "/" && !matches!(root.as_bytes(), [_, b':', b'/']) {
        root.pop();
    }
    // Normalizing repeated separators can conceal a credential-bearing URL.
    ensure!(
        Redactor::scan(&root).is_empty() && (root == path || Redactor::scan(path).is_empty()),
        "workspace directory may contain credentials"
    );
    Ok(root)
}

pub(crate) fn directory(cfg: &Config, input: &str) -> Result<String> {
    ensure!(
        !input.trim().is_empty() && !input.chars().any(char::is_control),
        "invalid workspace directory"
    );
    let path = input.trim().replace('\\', "/");
    let name = path.trim_end_matches('/');
    if let Some((_, roots)) = cfg
        .workspace_aliases
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
    {
        let [root] = roots.as_slice() else {
            bail!("workspace alias must have a single root; specify an absolute directory");
        };
        return normalize(root);
    }
    if matches!(path.as_str(), "." | "..")
        || path.starts_with("./")
        || path.starts_with("../")
        || (!path.starts_with(['/', '~']) && !path.contains(':') && name.contains('/'))
    {
        let absolute = std::env::current_dir()?.join(path);
        return normalize(
            absolute
                .to_str()
                .context("workspace directory is not UTF-8")?,
        );
    }
    normalize(&path)
}

pub fn change(
    cfg: &Config,
    root: &Path,
    session_id: &str,
    change: Change,
) -> Result<WorkspaceRecord> {
    let query = session_id.trim();
    ensure!(!query.is_empty(), "missing session ID");
    ensure!(
        !session_id.chars().any(char::is_control),
        "invalid session ID"
    );
    let _lock = KbLockGuard::acquire(root)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let mut data = Bindings::load(&db)?;
    let session = db.get_session_by_id_or_prefix(query)?;
    let known = data.bindings.contains_key(query);
    let (id, title, original, available) = match session {
        Some(s) if s.canonical_id == query || (!known && s.id == query) => {
            (s.canonical_id, s.title, s.cwd, true)
        }
        // An offline canonical ID can also be a prefix of another session.
        // Only its own previous binding may be changed in this case.
        _ if known && matches!(change, Change::Unbind | Change::Undo) => {
            (query.to_owned(), String::new(), String::new(), false)
        }
        _ => bail!("session not found or ambiguous; specify a complete session ID"),
    };
    ensure!(valid_id(&id), "invalid session ID");
    let undo = matches!(change, Change::Undo);
    let next = match change {
        Change::Bind(input) => Some(Assignment::Directory(directory(cfg, &input)?)),
        Change::General => Some(Assignment::General),
        Change::Unbind => None,
        Change::Undo => data
            .bindings
            .get(&id)
            .filter(|e| e.can_undo)
            .context("no workspace change to undo")?
            .previous
            .clone(),
    };
    let privacy = crate::privacy::Policy::load(root)?;
    ensure!(
        !matches!(&next, Some(Assignment::Directory(path)) if privacy.project(path)),
        "workspace excluded by privacy rules"
    );
    if data.assign(&id, next, undo) {
        data.save(&db)?;
    }
    Ok(data.record(id, title, original, available))
}

pub fn list(root: &Path, missing: bool, agent: Option<&str>) -> Result<Vec<WorkspaceRecord>> {
    let _lock = KbReadLock::acquire(root)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let data = Bindings::load(&db)?;
    list_records(&db, &data, missing, agent)
}

fn list_records(
    db: &Database,
    data: &Bindings,
    missing: bool,
    agent: Option<&str>,
) -> Result<Vec<WorkspaceRecord>> {
    let ids = data.active_ids_json()?;
    let agent = agent.unwrap_or_default().trim().to_ascii_lowercase();
    let sql = if missing {
        "SELECT canonical_id, title, cwd, 1 FROM sessions
         WHERE trim(cwd) = '' AND canonical_id NOT IN (SELECT value FROM json_each(?1))
           AND (?2 = '' OR lower(agent) = ?2)
         ORDER BY end_ts DESC, canonical_id"
    } else {
        "SELECT b.value, coalesce(s.title, ''), coalesce(s.cwd, ''), s.doc_id IS NOT NULL
         FROM json_each(?1) b LEFT JOIN sessions s ON s.canonical_id = b.value
         WHERE ?2 = '' OR lower(substr(b.value, 1, instr(b.value, ':') - 1)) = ?2
         ORDER BY s.end_ts DESC, b.value"
    };
    let mut stmt = db.conn.prepare(sql)?;
    let rows = stmt.query_map([ids, agent], |r| {
        Ok(data.record(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
