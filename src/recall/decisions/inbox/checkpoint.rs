//! A checkpoint records a complete inbox window, independent of pagination.
//! Personal marks remain separate. Reading a diff never advances its baseline.
use super::{
    marks::{digest, valid_hash},
    scan, scope_key, write_guard, Bindings, Config, Database, DecisionReport, InboxCoverage,
    InboxUpdate, Kind, Marks, Scan, SearchFilters, SearchOptions,
};
use crate::builder::atomic_write_durable;
use crate::model::{Role, Turn};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::{fs, io::ErrorKind, path::Path};

const FILE: &str = "_system/inbox-checkpoints.json";

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ChangeReason {
    NewItem,
    NewPending,
    UserUpdate,
    Due,
    Updated,
}

impl std::str::FromStr for ChangeReason {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(s))
            .map_err(|_| {
                anyhow::anyhow!("expected new_item, new_pending, user_update, updated or due")
            })
    }
}

impl ChangeReason {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::NewItem => " · 新增事项",
            Self::NewPending => " · 新增待核实记录",
            Self::UserUpdate => " · 新的用户更正",
            Self::Due => " · 延期已到",
            Self::Updated => " · 新增证据",
        }
    }
}

// Keep each 96-bit digest inline in the large sorted lists. The wire format
// stays lowercase hex, including for map keys. Borrow unescaped JSON strings
// so reading a history doesn't allocate for every individual message.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Fingerprint([u8; 24]);

impl Fingerprint {
    fn of(parts: &[&str]) -> Self {
        Self(digest(parts).as_bytes().try_into().unwrap())
    }
}

impl Serialize for Fingerprint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(std::str::from_utf8(&self.0).unwrap())
    }
}

impl<'de> Deserialize<'de> for Fingerprint {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(transparent)]
        struct Hex<'a>(#[serde(borrow)] Cow<'a, str>);
        let Hex(text) = Hex::deserialize(d)?;
        if !valid_hash(&text) {
            return Err(serde::de::Error::custom("invalid fingerprint"));
        }
        Ok(Self(text.as_bytes().try_into().unwrap()))
    }
}

// Store a set of references rather than only the last timestamp or a hash of
// the group. Two failures can share a timestamp, and old evidence can roll off.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Seen {
    key: String,
    refs: Vec<Fingerprint>,
    due: Option<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    saved_at: i64,
    items: Vec<Seen>,
    // 1.14.0 only saved visible evidence. Distinguish that from an empty scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sessions: Option<Vec<Fingerprint>>,
    // A session outside the last window can resume months later. Its current
    // revision alone cannot tell an append from a newly discovered session.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    older: BTreeMap<Fingerprint, MessageHistory>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct MessageHistory {
    revision: Fingerprint,
    turns: Vec<Fingerprint>,
}

fn turn_hash(id: &str, turn: Turn, text: &str) -> Fingerprint {
    let role = match turn.role {
        Role::Prompt => "p",
        Role::Assistant => "a",
    };
    Fingerprint::of(&[id, role, &turn.index.to_string(), text])
}

impl MessageHistory {
    pub(super) fn contains(&self, id: &str, turn: Turn, text: &str) -> bool {
        self.turns.binary_search(&turn_hash(id, turn, text)).is_ok()
    }
}

impl Snapshot {
    pub(super) fn history(&self, id: &str, cwd: &str) -> Option<&MessageHistory> {
        self.older.get(&Fingerprint::of(&[id, cwd]))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    scope: String,
    current: Snapshot,
    #[serde(deserialize_with = "Option::deserialize")]
    previous: Option<Snapshot>,
    can_undo: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoints {
    version: u32,
    entries: Vec<Project>,
}

fn scope(cfg: &Config, opts: &SearchOptions) -> String {
    digest(&[&scope_key(cfg, opts), &opts.limit.to_string()])
}

fn due(item: &InboxUpdate, now: i64) -> Option<i64> {
    item.personal.and_then(|m| m.until).filter(|&ts| ts <= now)
}

pub(crate) fn validate_checkpoints(bytes: &[u8]) -> Result<()> {
    Checkpoints::parse(bytes).map(|_| ())
}

impl Checkpoints {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let data: Self =
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid {FILE}"))?;
        ensure!(data.version == 1, "unsupported {FILE} version");
        ensure!(
            data.entries.windows(2).all(|w| w[0].scope < w[1].scope),
            "invalid scope order in {FILE}"
        );
        for entry in &data.entries {
            ensure!(
                valid_hash(&entry.scope) && (entry.can_undo || entry.previous.is_none()),
                "invalid project in {FILE}"
            );
            for s in std::iter::once(&entry.current).chain(&entry.previous) {
                ensure!(
                    s.saved_at > 0
                        && DateTime::from_timestamp(s.saved_at, 0).is_some()
                        && s.sessions
                            .as_ref()
                            .is_none_or(|ids| ids.windows(2).all(|w| w[0] < w[1]))
                        && s.items.windows(2).all(|w| w[0].key < w[1].key),
                    "invalid snapshot in {FILE}"
                );
                for history in s.older.values() {
                    ensure!(
                        history.turns.len() <= super::MAX_MESSAGES
                            && history.turns.windows(2).all(|w| w[0] < w[1]),
                        "invalid message fingerprints in {FILE}"
                    );
                }
                for item in &s.items {
                    ensure!(
                        valid_hash(&item.key)
                            && !item.refs.is_empty()
                            && item.refs.windows(2).all(|w| w[0] < w[1])
                            && item.due.is_none_or(|ts| ts > 0 && ts <= s.saved_at),
                        "invalid evidence in {FILE}"
                    );
                }
            }
        }
        Ok(data)
    }

    fn read(root: &Path) -> Result<Option<Vec<u8>>> {
        let path = root.join(FILE);
        match path.symlink_metadata() {
            Ok(m) => ensure!(m.is_file(), "{FILE} must be a regular file"),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        Ok(Some(fs::read(path)?))
    }

    fn load(root: &Path) -> Result<Self> {
        match Self::read(root)? {
            Some(bytes) => Self::parse(&bytes),
            None => Ok(Self {
                version: 1,
                entries: Vec::new(),
            }),
        }
    }

    fn find(&self, scope: &str) -> Result<usize, usize> {
        self.entries
            .binary_search_by(|p| p.scope.as_str().cmp(scope))
    }
}

struct CachedBaseline {
    bytes: Vec<u8>,
    scope: String,
    current: Option<Arc<Snapshot>>,
}

pub(super) fn baseline(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
) -> Result<Option<Arc<Snapshot>>> {
    // Recheck file type and exact contents even on a hit. An edit can preserve
    // both length and mtime, and a damaged undo entry must fail the whole read.
    // Only keep one validated, fingerprint-only scope in a long-lived process.
    static CACHE: Mutex<Option<CachedBaseline>> = Mutex::new(None);
    const CACHE_LIMIT: usize = 8 * 1024 * 1024;
    let Some(bytes) = Checkpoints::read(root)? else {
        return Ok(None);
    };
    let scope = scope(cfg, opts);
    if bytes.len() <= CACHE_LIMIT {
        let cache = CACHE.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(hit) = cache
            .as_ref()
            .filter(|c| c.scope == scope && c.bytes == bytes)
        {
            return Ok(hit.current.clone());
        }
    }
    let mut book = Checkpoints::parse(&bytes)?;
    let current = book
        .find(&scope)
        .ok()
        .map(|i| Arc::new(book.entries.swap_remove(i).current));
    if bytes.len() <= CACHE_LIMIT {
        *CACHE.lock().unwrap_or_else(|err| err.into_inner()) = Some(CachedBaseline {
            bytes,
            scope,
            current: current.clone(),
        });
    }
    Ok(current)
}

// Select by metadata before loading any transcript. Track revisions, not a wall-clock
// watermark: backfills, tied timestamps and edits can all keep an old date.
pub(super) fn window(
    db: &Database,
    bindings: &Bindings,
    filters: &SearchFilters,
    limit: usize,
    mode: Scan<'_>,
    coverage: &mut InboxCoverage,
) -> Result<Vec<(String, String)>> {
    let mut values = Vec::new();
    let clauses = crate::recall::build_filter_clauses(filters, &mut values);
    let mut sql = "SELECT s.canonical_id,s.cwd,s.content_hash FROM sessions s".to_owned();
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    sql.push_str(" ORDER BY s.end_ts DESC, s.canonical_id ASC");
    let mut query = db.conn.prepare(&sql)?;
    let mut rows = query.query(rusqlite::params_from_iter(&values))?;
    let mut window = Vec::with_capacity(limit);
    let mut pending = 0;
    let mut missing = Vec::new();
    let mut extra = 0;
    if matches!(mode, Scan::Changes(_, true)) {
        coverage.catch_up = Some(true);
    }
    let mut mode = mode;
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        let cwd = bindings.get(id).unwrap_or(row.get_ref(1)?.as_str()?);
        let hash = || -> Result<Fingerprint> {
            Ok(Fingerprint::of(&[id, cwd, row.get_ref(2)?.as_str()?]))
        };
        let recent = window.len() < limit;
        if let Scan::Save(snapshot, prior) = &mut mode {
            let revision = hash()?;
            if !recent {
                let key = Fingerprint::of(&[id, cwd]);
                if let Some(known) = prior
                    .and_then(|s| s.older.get(&key))
                    .filter(|h| h.revision == revision)
                {
                    snapshot.older.insert(key, known.clone());
                } else {
                    missing.push((id.to_owned(), key, revision));
                }
            }
            snapshot.sessions.get_or_insert_default().push(revision);
        }
        if let Scan::Changes(snapshot, catch_up) = &mode {
            if let Some(seen) = &snapshot.sessions {
                let known = seen.binary_search(&hash()?).is_ok();
                if recent && known {
                    // An unchanged older session may enter the recent window
                    // after another one was deleted. Its events are not new.
                    coverage
                        .unchanged
                        .insert(super::Redactor::redact_inplace(id));
                } else if !recent && !known {
                    if *catch_up {
                        extra += 1;
                        window.push((id.to_owned(), cwd.to_owned()));
                        continue;
                    }
                    pending += 1;
                }
            } else if !recent {
                coverage.more_sessions = true;
                break;
            }
        }
        if recent {
            window.push((id.to_owned(), cwd.to_owned()));
        } else {
            coverage.more_sessions = true;
        }
    }
    match mode {
        Scan::Save(snapshot, _) => {
            snapshot.sessions.get_or_insert_default().sort_unstable();
            // Only explicit saves compute these fingerprints. Reuse unchanged
            // histories and stream the rest without caching any message text.
            for batch in missing.chunks(limit) {
                let ids: Vec<_> = batch.iter().map(|v| v.0.as_str()).collect();
                db.visit_winners(&ids, |i, rec| {
                    let (id, key, revision) = &batch[i];
                    let mut turns: Vec<_> = super::source_turns(&rec)
                        .rev()
                        .filter_map(|mut turn| {
                            super::source_text(&rec, &mut turn, filters.range)
                                .map(|text| (turn, text))
                        })
                        .take(super::MAX_MESSAGES)
                        .filter(|(_, text)| text.len() <= super::MAX_BYTES)
                        .map(|(turn, text)| turn_hash(id, turn, text))
                        .collect();
                    turns.sort_unstable();
                    turns.dedup();
                    snapshot.older.insert(
                        *key,
                        MessageHistory {
                            revision: *revision,
                            turns,
                        },
                    );
                })?;
            }
        }
        Scan::Changes(snapshot, catch_up) => {
            if catch_up {
                ensure!(snapshot.sessions.is_some(), "旧检查点没有会话指纹，无法跨窗口补查。可先用 --since-last 查看并核对本批，再保存新检查点。");
                coverage.extra_sessions = Some(extra);
            }
            coverage.pending_sessions = snapshot.sessions.as_ref().map(|_| pending);
            coverage.checkpoint_gap = Some(
                coverage
                    .pending_sessions
                    .map_or(coverage.more_sessions, |n| n > 0),
            );
        }
        _ => unreachable!(),
    }
    Ok(window)
}

pub(super) fn compare(
    last: Option<&Snapshot>,
    report: &mut DecisionReport,
    coverage: &mut InboxCoverage,
    now: i64,
) {
    coverage.has_checkpoint = Some(last.is_some());
    coverage.checkpoint_at = last.map(|s| s.saved_at);
    // Without a baseline the active list is useful, but none of its rows
    // can yet be described as new.
    let Some(last) = last else { return };
    for row in report.items.as_mut().unwrap() {
        let item = row.inbox.as_mut().unwrap();
        let old = last
            .items
            .binary_search_by(|r| r.key.as_str().cmp(item.item_id.key()))
            .ok()
            .map(|i| &last.items[i]);
        let mut latest = None;
        let mut known = old.is_some();
        for &i in &row.evidence {
            let event = &mut report.events[i];
            let fresh = event.since_checkpoint != Some(false)
                && !coverage.unchanged.contains(&event.session_id)
                && old.is_none_or(|seen| {
                    seen.refs
                        .binary_search(&Fingerprint::of(&[&event.reference]))
                        .is_err()
                });
            event.since_checkpoint = Some(fresh);
            if fresh {
                latest = Some(event.kind);
            } else {
                known = true;
            }
        }
        item.change_reason = match latest {
            Some(_) if !known => Some(ChangeReason::NewItem),
            Some(Kind::Pending) => Some(ChangeReason::NewPending),
            Some(Kind::UserUpdate) => Some(ChangeReason::UserUpdate),
            Some(_) => Some(ChangeReason::Updated),
            None if due(item, now).is_some_and(|ts| Some(ts) != old.and_then(|s| s.due)) => {
                Some(ChangeReason::Due)
            }
            None => None,
        };
    }
}

#[derive(Serialize)]
pub struct CheckpointReceipt {
    pub has_checkpoint: bool,
    pub saved_at: Option<i64>,
    pub item_count: usize,
    pub can_undo: bool,
    pub changed: bool,
    #[serde(skip)]
    undo: bool,
}

impl CheckpointReceipt {
    pub fn render(&self) -> String {
        let action = if self.undo {
            "已撤销上次保存"
        } else if self.changed {
            "已保存检查点"
        } else {
            "检查点无变化"
        };
        if self.has_checkpoint {
            format!(
                "{action}，当前检查点覆盖 {} 项（含未翻页、已标记和已关闭事项）。\n",
                self.item_count
            )
        } else {
            format!("{action}，本范围已无检查点。\n")
        }
    }
}

pub fn update_checkpoint(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    undo: bool,
) -> Result<CheckpointReceipt> {
    let _guard = write_guard(root, opts.force_gate)?;
    ensure!(
        opts.cwd.as_deref().is_some_and(|s| !s.trim().is_empty()),
        "cwd is required"
    );
    let mut book = Checkpoints::load(root)?;
    let scope = scope(cfg, opts);
    let pos = book.find(&scope);
    let mut changed = true;
    if undo {
        let i = pos
            .ok()
            .filter(|&i| book.entries[i].can_undo)
            .context("no inbox checkpoint to undo in this scope")?;
        let entry = &mut book.entries[i];
        if let Some(previous) = entry.previous.take() {
            entry.current = previous;
            entry.can_undo = false;
        } else {
            book.entries.remove(i);
        }
    } else {
        let mut report = DecisionReport::default();
        let marks = Marks::load(root)?;
        let prior = pos.ok().map(|i| &book.entries[i].current);
        let mut snapshot = Snapshot {
            saved_at: Utc::now().timestamp(),
            sessions: Some(Vec::new()),
            items: Vec::new(),
            older: BTreeMap::new(),
        };
        scan(
            cfg,
            root,
            opts,
            &mut report,
            &marks,
            Scan::Save(&mut snapshot, prior),
            false,
        )?;
        let now = Utc::now().timestamp();
        let mut items = Vec::new();
        for row in report.items.unwrap() {
            let mut item = row.inbox.unwrap();
            marks.apply(&mut item, now);
            let mut refs: Vec<_> = row
                .evidence
                .iter()
                .map(|&i| Fingerprint::of(&[&report.events[i].reference]))
                .collect();
            refs.sort_unstable();
            refs.dedup();
            items.push(Seen {
                key: item.item_id.key().to_owned(),
                refs,
                due: due(&item, now),
            });
        }
        items.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        snapshot.saved_at = now;
        snapshot.items = items;
        match pos {
            Ok(i) => {
                let entry = &mut book.entries[i];
                if entry.current.items == snapshot.items
                    && entry.current.sessions == snapshot.sessions
                {
                    // Filling in fingerprints from an older version does not
                    // consume the user's single undo or move the baseline.
                    if entry.current.older == snapshot.older {
                        changed = false;
                    } else {
                        entry.current.older = snapshot.older;
                    }
                } else {
                    entry.previous = Some(std::mem::replace(&mut entry.current, snapshot));
                    entry.can_undo = true;
                }
            }
            Err(i) => book.entries.insert(
                i,
                Project {
                    scope: scope.clone(),
                    current: snapshot,
                    previous: None,
                    can_undo: true,
                },
            ),
        }
    }
    if changed {
        atomic_write_durable(&root.join(FILE), &serde_json::to_string(&book)?)?;
    }
    let current = book.find(&scope).ok().map(|i| &book.entries[i]);
    Ok(CheckpointReceipt {
        has_checkpoint: current.is_some(),
        saved_at: current.map(|p| p.current.saved_at),
        item_count: current.map_or(0, |p| p.current.items.len()),
        can_undo: current.is_some_and(|p| p.can_undo),
        changed,
        undo,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn baseline_rechecks_the_entire_file_including_other_scopes_and_undo() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join(FILE);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let cfg = Config::default();
        let opts = SearchOptions {
            cwd: Some("/work/fern".to_owned()),
            ..Default::default()
        };
        let other = SearchOptions {
            limit: opts.limit + 1,
            ..opts.clone()
        };
        let key = digest(&["session"]);
        let snap = json!({
            "saved_at": 10, "items": [], "sessions": [key],
            "older": {(&key): {"revision": key, "turns": [key]}}
        });
        let mut entries = vec![
            json!({"scope":scope(&cfg,&opts),"current":snap,"previous":null,"can_undo":false}),
            json!({"scope":scope(&cfg,&other),"current":snap,"previous":snap,"can_undo":true}),
        ];
        entries[1]["current"]["saved_at"] = json!(20);
        entries.sort_by(|a, b| a["scope"].as_str().cmp(&b["scope"].as_str()));
        let i = usize::from(entries[0]["scope"] != scope(&cfg, &opts));
        let mut data = json!({"version":1,"entries":entries});
        let bytes = serde_json::to_vec(&data).unwrap();
        fs::write(&path, &bytes).unwrap();
        let modified = path.metadata().unwrap().modified().unwrap();
        let read = || baseline(&cfg, root, &opts);
        let first = read().unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &read().unwrap().unwrap()));
        assert_eq!(baseline(&cfg, root, &other).unwrap().unwrap().saved_at, 20);
        assert_eq!(read().unwrap().unwrap().saved_at, 10);

        let rewrite = |data: &serde_json::Value| {
            let replacement = serde_json::to_vec(data).unwrap();
            assert_eq!(replacement.len(), bytes.len());
            fs::write(&path, replacement).unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        };
        data["entries"][i]["current"]["saved_at"] = json!(11);
        rewrite(&data);
        assert_eq!(read().unwrap().unwrap().saved_at, 11);
        assert_eq!(first.saved_at, 10);
        data["entries"][1 - i]["previous"]["older"][&key]["turns"][0] = json!("A".repeat(24));
        rewrite(&data);
        assert!(read().is_err());
        assert!(Checkpoints::load(root).is_err());
        fs::remove_file(&path).unwrap();
        assert!(read().unwrap().is_none());
        #[cfg(unix)]
        {
            let target = root.join("copy");
            fs::write(&target, bytes).unwrap();
            std::os::unix::fs::symlink(target, &path).unwrap();
            assert!(read().is_err());
        }
    }

    #[test]
    fn fingerprints_accept_escaped_hex_but_only_write_canonical_lowercase() {
        let hash = "abcdef0123456789abcdef01";
        let input = format!(r#""\u0061{}""#, &hash[1..]);
        let value: Fingerprint = serde_json::from_str(&input).unwrap();
        assert_eq!(serde_json::to_value(value).unwrap(), json!(hash));
        for invalid in [
            "a".repeat(23),
            "a".repeat(25),
            "F".repeat(24),
            "g".repeat(24),
        ] {
            assert!(serde_json::from_value::<Fingerprint>(json!(invalid)).is_err());
        }
    }
}
