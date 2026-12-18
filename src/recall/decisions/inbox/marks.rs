//! Personal state lives outside the rebuildable archive. Neither the storage
//! key nor the acknowledgement contains a path, a session ID or a quotation.
use super::{DecisionReport, Kind};
use crate::builder::atomic_write_durable;
use crate::model::Role;
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Local, Utc};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io::ErrorKind, path::Path, str::FromStr};

const FILE: &str = "_system/inbox.json";

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InboxView {
    #[default]
    Active,
    Marked,
    Review,
    Changes,
    All,
}

impl FromStr for InboxView {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Self::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(s))
            .map_err(|_| anyhow::anyhow!("expected active, marked, review, changes or all"))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SnoozeUntil {
    value: i64,
    relative: bool,
}

impl SnoozeUntil {
    fn deadline(self, now: i64) -> Result<i64> {
        let deadline = if self.relative {
            now.checked_add(self.value)
                .context("invalid --until duration")?
        } else {
            self.value
        };
        ensure!(
            deadline > now && DateTime::from_timestamp(deadline, 0).is_some(),
            "--until must be a future time"
        );
        Ok(deadline)
    }
}

impl FromStr for SnoozeUntil {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let until = if let Ok(date) = DateTime::parse_from_rfc3339(s) {
            Self {
                value: date.timestamp(),
                relative: false,
            }
        } else {
            let unit = match s.as_bytes().last() {
                Some(b's') => 1,
                Some(b'm') => 60,
                Some(b'h') => 3600,
                Some(b'd') => 86400,
                Some(b'w') => 604800,
                _ => bail!("--until requires a duration (e.g. 7d) or RFC3339 time"),
            };
            let value = s[..s.len() - 1]
                .parse::<i64>()
                .ok()
                .and_then(|n| n.checked_mul(unit))
                .context("invalid --until duration")?;
            Self {
                value,
                relative: true,
            }
        };
        until.deadline(Utc::now().timestamp())?;
        Ok(until)
    }
}

pub enum InboxChange {
    Check,
    Later(SnoozeUntil),
    Ignore,
    Clear,
    Undo,
}

pub(super) fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    // Encode only the 96 bits stored in the personal files.
    let mut key = String::with_capacity(24);
    const HEX: &[u8] = b"0123456789abcdef";
    for &byte in &hash.finalize()[..12] {
        key.push(HEX[(byte >> 4) as usize] as char);
        key.push(HEX[(byte & 15) as usize] as char);
    }
    key
}

pub(super) fn valid_hash(s: &str) -> bool {
    // A large checkpoint can contain hundreds of thousands of these keys.
    // Bitwise checks scan each fixed-width key without per-byte branches.
    s.len() == 24
        && s.bytes().fold(true, |ok, b| {
            ok & (b.is_ascii_digit() | matches!(b, b'a'..=b'f'))
        })
}

// Persistent key by project and subject. A separate revision prevents
// commands copied from an older page from dismissing unseen evidence.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct InboxId(String);

impl InboxId {
    pub(super) fn key(&self) -> &str {
        &self.0[3..27]
    }
}

impl std::fmt::Display for InboxId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for InboxId {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        ensure!(
            s.strip_prefix("i1-")
                .and_then(|v| v.split_once('-'))
                .is_some_and(|(k, r)| valid_hash(k) && valid_hash(r)),
            "invalid inbox item ID"
        );
        Ok(Self(s.to_owned()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonalState {
    Checked,
    Later,
    Ignored,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PersonalMark {
    pub state: PersonalState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewReason {
    Due,
    NewPending,
    UserUpdate,
}

#[derive(Serialize)]
pub struct InboxUpdate {
    pub item_id: InboxId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub personal: Option<PersonalMark>,
    pub can_undo: bool,
    pub hidden: bool,
    pub needs_review: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_reason: Option<ReviewReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_reason: Option<super::ChangeReason>,
    #[serde(skip)]
    pub(super) review_reference: Option<String>,
    #[serde(skip)]
    alerts: Vec<(u64, String, ReviewReason)>,
    #[serde(skip)]
    through: u64,
}

impl InboxUpdate {
    pub(in crate::recall::decisions) fn identify(
        cwd: &str,
        key: &str,
        report: &DecisionReport,
        evidence: &[usize],
    ) -> Self {
        let key = digest(&[cwd, key]);
        let mut revision = Sha256::new();
        let mut through = 0;
        let mut alerts = Vec::new();
        for &index in evidence {
            let event = &report.events[index];
            let time = event.origin.ts.map_or(0, |ts| (ts * 1000.).round() as u64);
            through = through.max(time);
            revision.update(time.to_le_bytes());
            revision.update([u8::from(event.ordered), event.kind as u8]);
            revision.update(event.reference.as_bytes());
            let reason = match event.kind {
                Kind::UserUpdate => ReviewReason::UserUpdate,
                Kind::Pending => ReviewReason::NewPending,
                _ => continue,
            };
            alerts.push((time, digest(&[&event.reference]), reason));
        }
        let revision = format!("{:x}", revision.finalize());
        Self {
            through,
            item_id: InboxId(format!("i1-{key}-{}", &revision[..24])),
            personal: None,
            can_undo: false,
            hidden: false,
            needs_review: false,
            review_reason: None,
            review_reference: None,
            change_reason: None,
            alerts,
        }
    }

    pub fn render(&self) -> String {
        let mut text = self.item_id.0.clone();
        self.append_details(&mut text);
        text.push('\n');
        text
    }

    // The caller decides whether this view needs the action ID.
    pub(in crate::recall::decisions) fn append_details(&self, text: &mut String) {
        if let Some(change) = self.change_reason.filter(|_| !self.needs_review) {
            text.push_str(change.label());
        }
        if let Some(mark) = self.personal {
            match mark.state {
                PersonalState::Checked => text.push_str(" · 个人已核实"),
                PersonalState::Ignored => text.push_str(" · 已忽略"),
                PersonalState::Later => {
                    let date = DateTime::from_timestamp(mark.until.unwrap(), 0)
                        .unwrap()
                        .with_timezone(&Local);
                    text.push_str(&format!(
                        " · 稍后看 {}",
                        date.format("%Y-%m-%d %H:%M:%S %:z")
                    ));
                }
            }
        }
        match self.review_reason {
            Some(ReviewReason::NewPending) => text.push_str(" · 新的待核实记录，需复查"),
            Some(ReviewReason::UserUpdate) => text.push_str(" · 用户已更正，需复查"),
            Some(ReviewReason::Due) => text.push_str(" · 已到期，需复查"),
            None if self.personal.is_none() && self.can_undo => text.push_str(" · 已清除标记"),
            None => (),
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
#[serde(deny_unknown_fields)]
struct Saved {
    mark: PersonalMark,
    // Latest dated evidence visible when the user acted, in milliseconds.
    through: u64,
    // A repeated failure in a different turn has a different reference.
    seen: Vec<String>,
    // Existing 1.13.0 marks can be read without inventing a locator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Origin {
    pub scope: String,
    pub anchors: Vec<Anchor>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct Anchor {
    pub session: String,
    // A rebuild can renumber rows. Never use this hint as identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<i64>,
    pub role: Role,
    pub index: usize,
    pub reference: String,
}

impl Origin {
    pub(super) fn capture(
        db: &super::Database,
        scope: String,
        report: &DecisionReport,
        evidence: &[usize],
    ) -> Result<Self> {
        let mut lookup = db
            .conn
            .prepare("SELECT doc_id FROM sessions WHERE canonical_id=?1")?;
        let mut hints = std::collections::HashMap::new();
        let mut anchors = Vec::with_capacity(evidence.len());
        for &i in evidence {
            let e = &report.events[i];
            if !hints.contains_key(&e.session_id) {
                hints.insert(
                    &e.session_id,
                    lookup
                        .query_row([&e.session_id], |row| row.get(0))
                        .optional()?,
                );
            }
            anchors.push(Anchor {
                session: digest(&[&e.cwd, &e.session_id]),
                doc_id: hints[&e.session_id],
                role: e.origin.role,
                index: e.origin.index,
                reference: digest(&[&e.reference]),
            });
        }
        Ok(Self { scope, anchors })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    key: String,
    #[serde(deserialize_with = "Option::deserialize")]
    current: Option<Saved>,
    #[serde(deserialize_with = "Option::deserialize")]
    previous: Option<Saved>,
    can_undo: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Marks {
    version: u32,
    entries: Vec<Entry>,
}

pub(crate) fn validate_marks(bytes: &[u8]) -> Result<()> {
    Marks::parse(bytes).map(|_| ())
}

impl Marks {
    fn parse(bytes: &[u8]) -> Result<Self> {
        let data: Self =
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid {FILE}"))?;
        ensure!(data.version == 1, "unsupported {FILE} version");
        ensure!(
            data.entries.windows(2).all(|w| w[0].key < w[1].key),
            "invalid or duplicate keys in {FILE}"
        );
        for entry in &data.entries {
            ensure!(
                valid_hash(&entry.key)
                    && entry.current != entry.previous
                    && (entry.can_undo || entry.previous.is_none()),
                "invalid entry in {FILE}"
            );
            for saved in entry.current.iter().chain(&entry.previous) {
                ensure!(
                    i64::try_from(saved.through)
                        .ok()
                        .and_then(DateTime::from_timestamp_millis)
                        .is_some(),
                    "invalid evidence time in {FILE}"
                );
                let valid = match saved.mark.state {
                    PersonalState::Later => saved
                        .mark
                        .until
                        .is_some_and(|ts| ts > 0 && DateTime::from_timestamp(ts, 0).is_some()),
                    _ => saved.mark.until.is_none(),
                };
                ensure!(
                    valid && saved.seen.iter().all(|h| valid_hash(h)),
                    "invalid personal state in {FILE}"
                );
                if let Some(origin) = &saved.origin {
                    ensure!(
                        valid_hash(&origin.scope)
                            && !origin.anchors.is_empty()
                            && origin.anchors.iter().all(|a| valid_hash(&a.session)
                                && valid_hash(&a.reference)
                                && a.doc_id.is_none_or(|id| id > 0)),
                        "invalid evidence locator in {FILE}"
                    );
                }
            }
        }
        Ok(data)
    }

    pub(super) fn load(root: &Path) -> Result<Self> {
        let path = root.join(FILE);
        match path.symlink_metadata() {
            Ok(m) => ensure!(m.is_file(), "{FILE} must be a regular file"),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Ok(Self {
                    version: 1,
                    entries: Vec::new(),
                })
            }
            Err(err) => return Err(err.into()),
        }
        Self::parse(&fs::read(path)?)
    }

    pub(super) fn origins(&self, undo: bool) -> impl Iterator<Item = &Origin> {
        self.entries.iter().filter_map(move |entry| {
            let saved = entry
                .current
                .as_ref()
                .or_else(|| entry.previous.as_ref().filter(|_| undo))?;
            saved.origin.as_ref()
        })
    }

    pub(super) fn apply(&self, item: &mut InboxUpdate, now: i64) {
        let Ok(pos) = self
            .entries
            .binary_search_by(|e| e.key.as_str().cmp(item.item_id.key()))
        else {
            return;
        };
        let entry = &self.entries[pos];
        item.can_undo = entry.can_undo;
        let Some(saved) = &entry.current else { return };
        item.personal = Some(saved.mark);
        // A wider view can introduce older evidence. At equal timestamps
        // or without a clock, compare the actual acknowledged turns.
        let alert = item.alerts.iter().rev().find(|(time, hash, _)| {
            (*time == 0 || *time >= saved.through) && !saved.seen.contains(hash)
        });
        item.review_reference = alert.map(|(_, hash, _)| hash.clone());
        item.review_reason = alert.map(|(_, _, reason)| *reason).or_else(|| {
            saved
                .mark
                .until
                .filter(|&ts| ts <= now)
                .map(|_| ReviewReason::Due)
        });
        item.needs_review = item.review_reason.is_some();
        item.hidden = !item.needs_review;
    }

    pub(super) fn change(
        &mut self,
        root: &Path,
        item: &InboxUpdate,
        change: InboxChange,
        origin: Origin,
        now: i64,
    ) -> Result<()> {
        let key = item.item_id.key();
        let idx = self
            .entries
            .binary_search_by(|entry| entry.key.as_str().cmp(key));
        let old = idx.ok().map(|i| &self.entries[i]);
        let current = old.and_then(|e| e.current.as_ref());
        let undo = matches!(change, InboxChange::Undo);
        let next = match change {
            InboxChange::Undo => old
                .filter(|e| e.can_undo)
                .context("no personal mark to undo")?
                .previous
                .clone(),
            InboxChange::Clear => None,
            _ => {
                let (state, until) = match change {
                    InboxChange::Check => (PersonalState::Checked, None),
                    InboxChange::Ignore => (PersonalState::Ignored, None),
                    InboxChange::Later(until) => (PersonalState::Later, Some(until.deadline(now)?)),
                    _ => unreachable!(),
                };
                Some(Saved {
                    mark: PersonalMark { state, until },
                    through: item.through,
                    origin: Some(origin),
                    seen: item
                        .alerts
                        .iter()
                        .filter(|(time, _, _)| *time == 0 || *time == item.through)
                        .map(|(_, key, _)| key.clone())
                        .collect(),
                })
            }
        };
        if current == next.as_ref() {
            return Ok(());
        }
        let previous = if undo { None } else { current.cloned() };
        if next.is_none() && previous.is_none() {
            self.entries.remove(idx.unwrap());
        } else {
            let entry = Entry {
                key: key.to_owned(),
                current: next,
                previous,
                can_undo: !undo,
            };
            match idx {
                Ok(pos) => self.entries[pos] = entry,
                Err(pos) => self.entries.insert(pos, entry),
            }
        }
        atomic_write_durable(&root.join(FILE), &serde_json::to_string_pretty(self)?)
    }
}
