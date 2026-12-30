//! Candidate discovery has no write path. Keep direct quotations distinct from
//! confirmed, possibly edited memory. Never promote assistant claims.
use super::{
    candidate_kind, context::direct_statement, decisions, recent_sessions, reference::seal,
    workspace_matches, DecisionKind, DecisionRange, Reference, SearchFilters, Workspace,
};
use crate::bindings::{directory, Bindings};
use crate::builder::KbReadLock;
use crate::config::Config;
use crate::db::Database;
use crate::extract::{budget_prefix, est_tokens};
use crate::memory::{self, Record, Status};
use crate::model::Role;
use crate::redact::Redactor;
use anyhow::{ensure, Result};
use chrono::{Local, NaiveDate, TimeZone, Utc};
use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

mod related;
mod rules;
use rules::RuleFile;
pub use rules::RuleReview;

#[derive(Serialize)]
pub struct SuggestionEvidence {
    pub session_id: String,
    pub reference: String,
    pub text: String,
    pub ts: Option<f64>,
}

#[derive(Debug, Serialize, PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionLevel {
    Single,
    Repeated,
    Recommended,
}

#[derive(Serialize)]
pub struct Suggestion {
    pub kind: &'static str,
    pub text: String,
    pub session_id: String,
    pub reference: String,
    pub pattern_key: String,
    pub level: SuggestionLevel,
    pub recurrence_count: usize,
    pub session_count: usize,
    pub first_seen: Option<NaiveDate>,
    pub last_seen: Option<NaiveDate>,
    pub evidence: Vec<SuggestionEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<RuleReview>,
}

fn unbullet(line: &str) -> &str {
    line.strip_prefix(['-', '*', '+'])
        .filter(|s| s.starts_with(char::is_whitespace))
        .map_or(line, str::trim_start)
}

// Inline paths and flags may be formatted as code. Only the surrounding
// prose can supply an instruction or a correction.
static INLINE_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([\w./:=+@-]+)`").unwrap());

// Keep negation, versions, paths and flag values intact. Quotes and their
// checksums always use the original message, never this comparison string.
pub(super) fn normalize(text: &str) -> String {
    let text = unbullet(text.trim()).trim_end_matches(['。', '！', '!', '；', ';']);
    // A final standalone "." or ".." can be a directory argument.
    let text = text
        .strip_suffix('.')
        .filter(|s| s.ends_with(char::is_alphanumeric) || s.ends_with('`'))
        .unwrap_or(text);
    let line = INLINE_TOKEN.replace_all(text, "$1");
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.contains(['/', '\\', '.', '-', '=', '_']) {
        line
    } else {
        line.to_lowercase()
    }
}

struct Pattern {
    // A correction without an explicit durable cue needs another session.
    durable_kind: Option<&'static str>,
    evidence: Vec<SuggestionEvidence>,
}

impl Pattern {
    fn finish(mut self, key: &str, recent: f64, file: Option<&RuleFile>) -> Option<Suggestion> {
        self.evidence
            .sort_by(|a, b| b.ts.unwrap_or(0.).total_cmp(&a.ts.unwrap_or(0.)));
        let first = &self.evidence[0];
        let session_count = self
            .evidence
            .iter()
            .map(|e| &e.session_id)
            .collect::<HashSet<_>>()
            .len();
        if session_count < 2 && (file.is_some() || self.durable_kind.is_none()) {
            return None;
        }
        let mut dated = self
            .evidence
            .iter()
            .take_while(|e| e.ts.is_some_and(|ts| ts >= recent));
        let level = if session_count < 2 {
            SuggestionLevel::Single
        } else if dated.clone().count() >= 3 && dated.any(|e| e.session_id != first.session_id) {
            SuggestionLevel::Recommended
        } else {
            SuggestionLevel::Repeated
        };
        let date = |ts: f64| {
            Local
                .timestamp_opt(ts as i64, 0)
                .single()
                .map(|d| d.date_naive())
        };
        Some(Suggestion {
            kind: self.durable_kind.unwrap_or("rule"),
            text: first.text.clone(),
            session_id: first.session_id.clone(),
            reference: first.reference.clone(),
            pattern_key: format!("p1-{}", hex::encode(Sha256::digest(key.as_bytes()))),
            level,
            recurrence_count: self.evidence.len(),
            session_count,
            first_seen: self.evidence.iter().rev().find_map(|e| e.ts).and_then(date),
            last_seen: first.ts.and_then(date),
            rule: file.map(|file| file.review(&first.text)),
            evidence: self.evidence,
        })
    }
}

struct Candidates {
    rules: bool,
    blocked: HashSet<String>,
    patterns: HashMap<String, Pattern>,
}

impl Candidates {
    fn observe(
        &mut self,
        id: &str,
        index: usize,
        prompt: &str,
        ts: Option<f64>,
        hidden: &HashSet<&str>,
    ) {
        if prompt.contains("```")
            || prompt.contains("~~~")
            || prompt.contains("… [中间已截断] …")
            || prompt.starts_with("[external_agent_tool_")
        {
            return;
        }
        let mut seen = HashSet::new();
        // Reuse decision extraction's line boundaries, including its quoted
        // paragraphs and indented code exclusions. Count once per prompt.
        decisions::sentences(prompt, |pos, text| {
            if seen.len() >= 64
                || text.chars().take(361).count() > 360
                || text.contains("***")
                || text.contains("[REDACTED")
            {
                return;
            }
            let prose = INLINE_TOKEN.replace_all(unbullet(text), "token");
            let kind = candidate_kind(&prose);
            let eligible = if self.rules {
                matches!(kind, Some("rule" | "workflow" | "pitfall"))
            } else {
                kind.is_some()
            };
            if !eligible
                && (!direct_statement(&prose)
                    || decisions::classify(Role::Prompt, &prose) != Some(DecisionKind::UserUpdate))
            {
                return;
            }
            let key = normalize(text);
            if hidden.contains(key.as_str())
                || self.blocked.contains(&key)
                || seen.contains(&key)
                || !Redactor::scan(text).is_empty()
            {
                return;
            }
            seen.insert(key.clone());
            let at = format!("prompt #{index} @ char {}", prompt[..pos].chars().count());
            let group = self.patterns.entry(key).or_insert_with(|| Pattern {
                durable_kind: kind,
                evidence: Vec::new(),
            });
            group.evidence.push(SuggestionEvidence {
                text: text.to_owned(),
                session_id: id.to_owned(),
                reference: seal(id, &at, prompt),
                ts,
            });
        });
    }
}

pub fn suggest(cfg: &Config, root: &Path, cwd: &str) -> Result<Vec<Suggestion>> {
    suggest_in(cfg, root, cwd, DecisionRange::default(), None)
}

/// Recompute recurrence from the current project snapshot. Neither edits to
/// memory nor feedback counters provide evidence of a new occurrence.
pub fn suggest_in(
    cfg: &Config,
    root: &Path,
    cwd: &str,
    range: DecisionRange,
    target: Option<&str>,
) -> Result<Vec<Suggestion>> {
    let lock = KbReadLock::acquire(root)?;
    let db = Database::open_snapshot(root, &lock)?;
    db.ensure_consistent_for_read(root)?;
    let bindings = Bindings::load(&db)?;
    let project = memory::scope(cfg, cwd)?;
    let scope = Workspace::new(cfg, &project).scope(&db, &bindings)?;
    ensure!(scope.is_some(), "a project is required");
    let file = target
        .map(|name| RuleFile::load(Path::new(&directory(cfg, cwd)?), name))
        .transpose()?;
    let filters = SearchFilters {
        range,
        scope,
        agent: None,
        tag: None,
    };
    // Resolve edited originals independently of the scan window. Filters
    // such as --since must never reintroduce an already saved pattern.
    let mut saved = memory::entries_in(cfg, root, &project)?;
    if file.is_some() {
        memory::resolve_statuses(cfg, &db, &bindings, &mut saved)?;
    }
    let folded = FoldedQuotes::from_records(&db, &saved)?;
    let mut blocked = HashSet::new();
    let mut active = HashSet::new();
    for m in saved {
        if file.is_some() && m.status == Status::Active {
            active.insert(normalize(&m.text));
            continue;
        }
        blocked.insert(normalize(&m.text));
        let Some(source) = m.source else {
            continue;
        };
        let Some(rec) = source.in_project(cfg, &db, &bindings, &m.cwd)? else {
            continue;
        };
        if let Some(quote) = source.reference.parse::<Reference>()?.prompt_sentence(&rec) {
            blocked.insert(normalize(quote));
        }
    }
    // A metadata-only replacement leaves a superseded copy of the exact
    // same text. Only the current, verified selection matters for review.
    blocked.retain(|key| !active.contains(key));
    let mut candidates = Candidates {
        rules: file.is_some(),
        blocked,
        patterns: HashMap::new(),
    };
    let now = Utc::now().timestamp_micros() as f64 / 1e6;
    let sessions = recent_sessions(&db, &filters, 24, 0)?;
    let ids: Vec<_> = sessions.iter().map(|(_, id, _)| id.as_str()).collect();
    db.visit_winners(&ids, |slot, rec| {
        let cwd = bindings.get(&rec.canonical_id).unwrap_or(&sessions[slot].2);
        let hidden = folded.in_project(cfg, cwd);
        for (index, prompt) in rec.prompts.iter().enumerate().rev().take(16) {
            let ts = rec
                .timeline
                .iter()
                .find(|t| t.role == Role::Prompt && t.index == index)
                .and_then(|t| t.ts)
                .filter(|&ts| ts > 0. && ts <= now);
            if range.contains(ts) {
                candidates.observe(&rec.canonical_id, index, prompt, ts, &hidden);
            }
        }
    })?;
    let recent = now - 30. * 86_400.;
    let mut out: Vec<_> = candidates
        .patterns
        .into_iter()
        .filter_map(|(key, group)| group.finish(&key, recent, file.as_ref()))
        .collect();
    let rank = |s: &Suggestion| {
        (
            s.rule.as_ref().is_some_and(|r| r.status == "not_found"),
            s.level,
            s.session_count,
            s.recurrence_count,
        )
    };
    out.sort_by(|a, b| {
        rank(b)
            .cmp(&rank(a))
            .then_with(|| {
                b.evidence[0]
                    .ts
                    .unwrap_or(0.)
                    .total_cmp(&a.evidence[0].ts.unwrap_or(0.))
            })
            .then_with(|| a.pattern_key.cmp(&b.pattern_key))
    });
    out.truncate(20);
    Ok(out)
}

/// Match both the edited memory and its checked user sentence. A child
/// project's implementation must never hide a parent's outstanding rule.
#[derive(Default)]
pub(super) struct FoldedQuotes(HashMap<String, HashSet<String>>);

impl FoldedQuotes {
    pub(super) fn from_records(db: &Database, records: &[Record]) -> Result<Self> {
        let mut folded = Self::default();
        for record in records.iter().filter(|r| r.folded()) {
            let hidden = folded.0.entry(record.cwd.clone()).or_default();
            hidden.insert(normalize(&record.text));
            // Active sources were checked against this locked snapshot,
            // including their project and checksum.
            let Some(source) = &record.source else {
                continue;
            };
            let Some(rec) = db.load_winning_source_record(&source.session_id)? else {
                continue;
            };
            if let Some(quote) = source.reference.parse::<Reference>()?.prompt_sentence(&rec) {
                hidden.insert(normalize(quote));
            }
        }
        Ok(folded)
    }

    pub(super) fn load(cfg: &Config, root: &Path, db: &Database, scope: &str) -> Result<Self> {
        let mut entries = memory::entries_in(cfg, root, scope)?;
        if !entries.iter().any(|r| r.enforcement.is_some()) {
            return Ok(Self::default());
        }
        memory::resolve_statuses(cfg, db, &Bindings::load(db)?, &mut entries)?;
        Self::from_records(db, &entries)
    }

    pub(super) fn in_project(&self, cfg: &Config, cwd: &str) -> HashSet<&str> {
        self.0
            .iter()
            .filter(|(project, _)| workspace_matches(cfg, project, cwd))
            .flat_map(|(_, phrases)| phrases.iter().map(String::as_str))
            .collect()
    }
}

pub(super) fn active_line(r: &Record, cwd: &str) -> String {
    let scope = if r.cwd == cwd {
        String::new()
    } else {
        format!("{} · ", r.cwd)
    };
    let decay = r
        .decay_type
        .map(|kind| format!(" · 失效因素 {}", kind.label()))
        .unwrap_or_default();
    let review = r
        .review_hint()
        .map(|hint| format!(" · {hint}"))
        .unwrap_or_default();
    format!(
        "- {scope}{} · {}{decay}{review} · {} [{}]\n",
        r.key,
        r.text,
        r.updated_at.with_timezone(&chrono::Local).date_naive(),
        r.id
    )
}

pub(super) fn confirmed(
    records: &[Record],
    cwd: &str,
    topic: &str,
    budget: usize,
    inline: bool,
) -> String {
    let needle = topic.to_lowercase();
    let mut lines = String::new();
    let mut used = 0;
    let mut omitted = 0;
    let mut uncertain = 0;
    let mut folded = 0;
    for r in records {
        if !needle.is_empty()
            && ![&r.key, &r.text]
                .iter()
                .any(|s| s.to_lowercase().contains(&needle))
        {
            continue;
        }
        if r.status != Status::Active {
            if matches!(
                r.status,
                Status::Pending | Status::Conflict | Status::Expired
            ) {
                uncertain += 1
            }
            continue;
        }
        if r.folded() {
            folded += 1;
            continue;
        }
        let line = active_line(r, cwd);
        let cost = est_tokens(&line);
        if used + cost + 40 <= budget {
            used += cost;
            lines.push_str(&line)
        } else {
            omitted += 1;
        }
    }
    if lines.is_empty() && omitted == 0 && uncertain == 0 && inline {
        return String::new();
    }
    let mut header = if lines.is_empty() && omitted + folded == 0 {
        "当前范围无有效记忆。\n".to_owned()
    } else {
        "已确认的项目记忆\n".to_owned()
    };
    let mut notes = Vec::new();
    if folded > 0 && !inline {
        notes.push(format!("{folded} 条已落实并折叠"));
    }
    if uncertain > 0 {
        notes.push(format!("{uncertain} 条待核实、冲突或过期"));
    }
    if omitted > 0 {
        notes.push(format!("{omitted} 条超出预算"));
    }
    if !notes.is_empty() {
        header.push_str(&format!("{}。可查 memory list。\n", notes.join("，")));
    }
    if est_tokens(&header) + est_tokens(&lines) > budget {
        return budget_prefix("记忆预算不足。\n", budget).to_string();
    }
    header + &lines
}
