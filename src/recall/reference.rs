//! Resolve a position against the winning redacted source, without falling
//! back to a fuzzy search, another record or a re-ordered role array.
use super::context::{marker, message};
use super::enforce_token_budget;
use crate::builder::KbReadLock;
use crate::db::{Database, SourceRecordRow};
use crate::extract::{budget_prefix, est_tokens, sentence_spans};
use crate::model::{Phase, Role, Turn};
use crate::redact::Redactor;
use anyhow::{anyhow, ensure, Result};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::str::FromStr;
use std::sync::LazyLock;

// Keep database keys for checksums and accounting. A display mask like
// "codex:***" is neither unique nor a usable key for opening a citation.
const ALIAS: &str = "@engram-";

fn alias(id: &str) -> String {
    format!("{ALIAS}{}", hex::encode(&Sha256::digest(id)[..16]))
}

pub(super) fn display_id(id: &str) -> String {
    let safe = Redactor::redact_inplace(id);
    if safe == id {
        safe
    } else {
        alias(id)
    }
}

pub(super) fn lookup(db: &Database, input: &str) -> Result<Option<crate::db::StoredSession>> {
    let key = input.trim();
    let Some(digest) = key.strip_prefix(ALIAS) else {
        return db.get_session_by_id_or_prefix(key);
    };
    // Only a complete alias can select a masked session. Stream the ID
    // index on this rare path, without loading bodies or persisting a map.
    if digest.len() != 32 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let key = key.to_ascii_lowercase();
    let mut stmt = db.conn.prepare("SELECT canonical_id FROM sessions")?;
    let mut rows = stmt.query([])?;
    let mut found = None;
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        if alias(id) == key && display_id(id) == key {
            ensure!(found.is_none(), "会话代号不唯一，请重新检索");
            found = Some(id.to_owned());
        }
    }
    match found {
        Some(id) => db.get_session_by_id_or_prefix(&id),
        None => Ok(None),
    }
}

#[derive(Debug)]
pub struct Reference {
    role: Role,
    index: usize,
    offset: usize,
    check: Option<String>,
}

impl FromStr for Reference {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(prompt|assistant) #(0|[1-9][0-9]{0,19}) @ char (0|[1-9][0-9]{0,19})(?:~([a-f0-9]{16}))?$").unwrap()
        });
        let parts = PATTERN
            .captures(input.trim())
            .ok_or_else(|| anyhow!("无效的消息引用"))?;
        Ok(Self {
            role: if &parts[1] == "prompt" {
                Role::Prompt
            } else {
                Role::Assistant
            },
            index: parts[2].parse()?,
            offset: parts[3].parse()?,
            check: parts.get(4).map(|m| m.as_str().to_owned()),
        })
    }
}

// Detect changes to this message, not later appends to the same session.
// This is a consistency check, not a credential or an authorization token.
fn checksum(id: &str, location: &str, text: &str) -> String {
    let mut h = Sha256::new();
    for part in [id, location, text] {
        h.update((part.len() as u64).to_le_bytes());
        h.update(part.as_bytes());
    }
    hex::encode(h.finalize())[..16].to_owned()
}

pub(super) fn seal(id: &str, location: &str, text: &str) -> String {
    format!("{location}~{}", checksum(id, location, text))
}

struct Target<'a> {
    pos: Option<usize>,
    turn: Turn,
    text: &'a str,
    byte: usize,
}

impl Reference {
    pub(crate) fn valid_for(&self, rec: &SourceRecordRow) -> bool {
        self.check.is_some() && self.resolve(rec).is_ok()
    }

    /// Only a verified user quote at the start of a sentence can suppress
    /// another suggestion. Never infer a quote from an adjacent message.
    pub(super) fn prompt_sentence<'a>(&self, rec: &'a SourceRecordRow) -> Option<&'a str> {
        if self.role != Role::Prompt || self.check.is_none() {
            return None;
        }
        let target = self.resolve(rec).ok()?;
        sentence_spans(target.text)
            .into_iter()
            .find_map(|(pos, text)| (pos == target.byte).then_some(text))
    }

    pub(super) fn verifies(&self, rec: &SourceRecordRow, origin: Turn, quote: &str) -> bool {
        self.check.is_some()
            && !quote.is_empty()
            && self.resolve(rec).is_ok_and(|target| {
                target.turn == origin && target.text[target.byte..].starts_with(quote)
            })
    }

    fn resolve<'a>(&self, rec: &'a SourceRecordRow) -> Result<Target<'a>> {
        let pos = rec
            .timeline
            .iter()
            .position(|t| t.role == self.role && t.index == self.index);
        let turn = pos
            .map(|i| rec.timeline[i])
            .unwrap_or_else(|| match self.role {
                Role::Prompt => Turn::prompt(self.index, None),
                Role::Assistant => Turn::assistant(self.index, None),
            });
        let text = message(rec, turn).ok_or_else(|| anyhow!("引用失效，找不到对应消息"))?;
        if let Some(check) = &self.check {
            let location = format!("{} #{} @ char {}", turn.label(), self.index, self.offset);
            ensure!(
                *check == checksum(&rec.canonical_id, &location, text),
                "引用失效，消息或位置已变化，请重新检索"
            );
        }
        let (byte, _) = text
            .char_indices()
            .nth(self.offset)
            .ok_or_else(|| anyhow!("引用失效，字符位置超出消息范围"))?;
        Ok(Target {
            pos,
            turn,
            text,
            byte,
        })
    }
}

fn focus(target: &Target<'_>, budget: usize) -> String {
    // Reserve most of the budget for text starting exactly at the offset.
    let before = &target.text[..target.byte];
    let start = before
        .char_indices()
        .rev()
        .nth((budget / 5).min(240))
        .map_or(0, |(i, _)| i);
    let prefix = if start > 0 { "…" } else { "" };
    let slice = &target.text[start..];
    let body = budget_prefix(slice, budget.saturating_sub(2));
    let suffix = if body.len() < slice.len() { "…" } else { "" };
    format!("{prefix}{body}{suffix}")
}

fn render(rec: &SourceRecordRow, at: &Reference, budget: usize) -> Result<String> {
    let target = at.resolve(rec)?;
    let state = if at.check.is_some() {
        "已校验"
    } else {
        "旧位置未校验"
    };
    let note = if target.pos.is_none() {
        " · 消息顺序未知"
    } else {
        ""
    };
    let header = format!("{} · {state}{note}\n", display_id(&rec.canonical_id));
    let label = format!("**[{} @ char {}]**\n", marker(target.turn), at.offset);
    let room = budget.saturating_sub(est_tokens(&header) + est_tokens(&label) + 1);
    let mut before = String::new();
    let mut after = String::new();
    if let Some(i) = target.pos.filter(|_| room >= 120) {
        let real = |t: &&Turn| {
            t.phase != Phase::Commentary
                && message(rec, **t).is_some_and(|s| !s.starts_with("[external_agent_tool_"))
        };
        let adjacent = |j: usize| {
            let t = rec.timeline[j];
            let s = message(rec, t).unwrap_or_default();
            let name = format!("**[{}]**\n", marker(t));
            let budget = (room / 5).min(240).saturating_sub(est_tokens(&name) + 4);
            if budget < 6 {
                return String::new();
            }
            let part = budget_prefix(s, budget);
            let tail = if part.len() < s.len() { "…" } else { "" };
            let gap = if j.abs_diff(i) > 1 { "…\n" } else { "" };
            if j < i {
                format!("{name}{part}{tail}\n{gap}")
            } else {
                format!("{gap}{name}{part}{tail}\n")
            }
        };
        if let Some((j, _)) = rec.timeline[..i]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, t)| real(t))
        {
            before = adjacent(j);
        }
        if let Some((j, _)) = rec
            .timeline
            .iter()
            .enumerate()
            .skip(i + 1)
            .find(|(_, t)| real(t))
        {
            after = adjacent(j);
        }
    }
    let available = room.saturating_sub(est_tokens(&before) + est_tokens(&after));
    let excerpt = focus(&target, available);
    let body = format!("{header}{before}{label}{excerpt}\n{after}");
    Ok(enforce_token_budget(
        &Redactor::redact_inplace(&body),
        budget,
    ))
}

pub fn show_at(
    root: &Path,
    session_id: &str,
    at: &Reference,
    budget: usize,
) -> Result<Option<String>> {
    ensure!(budget > 0, "max_tokens must be positive");
    let _lock = KbReadLock::acquire(root)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let Some(session) = lookup(&db, session_id)? else {
        return Ok(None);
    };
    let rec = db
        .load_winning_source_record(&session.canonical_id)?
        .ok_or_else(|| anyhow!("引用失效，缺少归档正文"))?;
    render(&rec, at, budget).map(Some)
}
