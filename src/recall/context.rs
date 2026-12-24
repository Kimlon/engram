//! Project-scoped handoff. Every statement comes from a stored message, never
//! from executing a historical command or reading a path mentioned in it.
use super::{
    collect_search_terms, enforce_token_budget, format_ymdhms, load_gate, search, source_matches,
    SearchOptions, SourceMatch,
};
use crate::builder::{check_sources, KbReadLock, SourceTimings};
use crate::config::Config;
use crate::db::{clip_str, Database, SourceRecordRow, StoredSession};
use crate::extract::{budget_prefix, est_tokens};
use crate::model::{Phase, Role, SearchHit, Turn};
use crate::redact::Redactor;
use crate::tokenizer::{QueryConcept, Tokenizer};
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

mod brief;
pub(super) use brief::{brief_with_memories, direct_statement};
pub use brief::{candidate_kind, project_brief, ProjectBrief};

pub(super) fn message(record: &SourceRecordRow, turn: Turn) -> Option<&str> {
    match turn.role {
        Role::Prompt => record.prompts.get(turn.index),
        Role::Assistant => record.asst.get(turn.index),
    }
    .map(String::as_str)
}

fn locate(record: &SourceRecordRow, hit: &SourceMatch<'_>) -> Option<usize> {
    record
        .timeline
        .iter()
        .position(|turn| turn.label() == hit.role && turn.index == hit.index)
}

pub(super) fn marker(turn: Turn) -> String {
    let phase = match turn.phase {
        Phase::Unknown => "",
        Phase::Commentary => " · 过程",
        Phase::FinalAnswer => " · 最终答复",
    };
    let time = turn
        .ts
        .map(|ts| format!(" · {}", format_ymdhms(ts)))
        .unwrap_or_default();
    format!("{} #{}{phase}{time}", turn.label(), turn.index)
}

/// Include a substantive reply even if there were many progress updates.
/// A new prompt starts a different exchange, so it is a hard boundary.
fn reply_after(rec: &SourceRecordRow, pos: usize) -> Option<usize> {
    let turn = rec.timeline[pos];
    if turn.role == Role::Assistant && turn.phase != Phase::Commentary {
        return None;
    }
    (pos + 1..rec.timeline.len())
        .take_while(|&i| rec.timeline[i].role == Role::Assistant)
        .find(|&i| rec.timeline[i].phase != Phase::Commentary)
}

// An early match can predate the decision by dozens of turns. Pull short,
// attributed quotations from the same exchange or another matching turn.
// Select recent conclusions first, then render everything in source order.
fn add_followups(
    rec: &SourceRecordRow,
    s: &StoredSession,
    terms: &[String],
    center: usize,
    excerpts: &mut BTreeMap<usize, Vec<String>>,
    budget: usize,
) {
    let reply = reply_after(rec, center);
    if let Some(i) = reply {
        if let Some(text) = message(rec, rec.timeline[i]) {
            excerpts
                .entry(i)
                .or_insert_with(|| vec![clip_str(text, (budget / 6).clamp(40, 360))]);
        }
    }
    let mut room = budget / 3;
    let mut relevance = BTreeMap::new();
    for c in &s.conclusions {
        let Some(turn) = c.origin else { continue };
        let Some(pos) = rec.timeline.iter().position(|t| *t == turn) else {
            continue;
        };
        let Some(text) = message(rec, turn) else {
            continue;
        };
        let quote = c.text.strip_suffix("...").unwrap_or(&c.text).trim();
        if quote.is_empty()
            || !text.contains(quote)
            || excerpts
                .get(&pos)
                .is_some_and(|parts| parts.iter().any(|v| v.contains(quote)))
        {
            continue;
        }
        if !*relevance.entry(pos).or_insert_with(|| {
            if pos == center || Some(pos) == reply {
                return true;
            }
            let folded = text.to_lowercase();
            terms.iter().any(|t| folded.contains(t))
        }) {
            continue;
        }
        let cost = est_tokens(quote)
            + if excerpts.contains_key(&pos) {
                4
            } else {
                est_tokens(&marker(turn)) + 8
            };
        if cost > room {
            continue;
        }
        room -= cost;
        excerpts.entry(pos).or_default().push(quote.to_owned());
    }
}

pub(super) fn timeline(
    cfg: &Config,
    rec: &SourceRecordRow,
    s: &StoredSession,
    query: Option<&str>,
    budget: usize,
) -> String {
    if rec.timeline.is_empty() {
        return "来源缺少可靠的消息顺序。可用 full 查看分角色正文。\n".to_owned();
    }
    let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) else {
        let mut body = String::new();
        for &turn in &rec.timeline {
            if let Some(text) = message(rec, turn) {
                let excerpt = clip_str(text, budget.saturating_mul(4));
                body.push_str(&format!("**[{}]**\n{excerpt}\n\n", marker(turn)));
                if body.len() > budget.saturating_mul(6) {
                    break;
                }
            }
        }
        return enforce_token_budget(&body, budget);
    };
    let tokenizer = Tokenizer::new(&cfg.domain_words, &cfg.synonyms);
    let expanded = tokenizer.expand_query(q);
    let terms = collect_search_terms(
        &expanded.raw.to_lowercase(),
        &expanded.primary_terms,
        &expanded.synonym_terms,
    );
    let hit = source_matches(rec, &terms, 1).into_iter().next();
    let Some((hit, center)) = hit.and_then(|hit| locate(rec, &hit).map(|p| (hit, p))) else {
        return "已归档的消息中未找到匹配段落。\n".to_owned();
    };

    let mut excerpts = BTreeMap::new();
    for pos in center.saturating_sub(1)..(center + 4).min(rec.timeline.len()) {
        let Some(text) = message(rec, rec.timeline[pos]) else {
            continue;
        };
        let excerpt = if pos == center {
            hit.excerpt((budget / 3).clamp(40, 1800).max(hit.length))
        } else if budget < 260 && pos < center {
            continue;
        } else {
            clip_str(text, (budget / 9).clamp(12, 420))
        };
        excerpts.insert(pos, vec![excerpt]);
    }
    if budget >= 400 {
        // Keep the question with a located artifact even across many progress
        // updates. Only the preceding prompt in this exchange can qualify.
        if rec.timeline[center].role == Role::Assistant
            && !super::artifacts::requested(&expanded.raw).is_empty()
        {
            if let Some(i) = rec.timeline[..center]
                .iter()
                .rposition(|t| t.role == Role::Prompt)
            {
                if let Some(text) = message(rec, rec.timeline[i]) {
                    excerpts
                        .entry(i)
                        .or_insert_with(|| vec![clip_str(text, (budget / 8).min(220))]);
                }
            }
        }
        let core: Vec<_> = tokenizer
            .concepts(&expanded, true)
            .into_iter()
            .flat_map(|g| g.terms)
            .collect();
        add_followups(
            rec,
            s,
            if core.is_empty() { &terms } else { &core },
            center,
            &mut excerpts,
            budget,
        );
    }
    let mut body = String::new();
    let mut previous = None;
    for (pos, mut parts) in excerpts {
        // The focused span may come after a quoted decision in the same turn.
        if parts.len() > 1 {
            let original = message(rec, rec.timeline[pos]).unwrap_or_default();
            parts.sort_by_cached_key(|part| original.find(part.trim_matches('.')));
        }
        let excerpt = parts.join("\n…\n");
        if previous.is_some_and(|i| pos > i + 1) {
            body.push_str("…\n\n");
        }
        body.push_str(&format!(
            "**[{}]**\n{excerpt}\n\n",
            marker(rec.timeline[pos])
        ));
        previous = Some(pos);
    }
    enforce_token_budget(&body, budget)
}

#[derive(Serialize, Default)]
pub struct IndexSnapshot {
    pub checked_at: Option<String>,
    pub has_unindexed_changes: bool,
}

impl IndexSnapshot {
    pub fn read(cfg: &Config, root: &Path) -> Result<Self> {
        Self::measured(cfg, root, &mut SourceTimings::default())
    }

    pub(super) fn measured(cfg: &Config, root: &Path, timings: &mut SourceTimings) -> Result<Self> {
        Ok(Self {
            checked_at: load_gate(root).map(|gate| gate.checked_at),
            has_unindexed_changes: check_sources(cfg, root, timings)?,
        })
    }

    pub fn notice(&self) -> String {
        if !self.has_unindexed_changes {
            return String::new();
        }
        format!(
            "检测到未索引变化。索引检查时间 {}。可用 engram build 或 engram_refresh 刷新。\n",
            self.checked_at.as_deref().unwrap_or("未知")
        )
    }
}

#[derive(Serialize)]
struct Evidence {
    #[serde(skip)]
    request: Option<usize>,
    #[serde(skip)]
    matched: Option<String>,
    kind: String,
    origin: Option<Turn>,
    text: String,
}

impl Evidence {
    fn corrected_request<'a>(&self, rec: &'a SourceRecordRow) -> Option<&'a str> {
        rec.prompts.get(self.request?).map(String::as_str)
    }

    // The final allowance may shrink after headings and earlier evidence.
    // Fall back to a slice starting at the hit, never to a partial identifier.
    // Return whether the start changed so the brief can switch references.
    fn shorten(&mut self, limit: usize) -> Option<bool> {
        let len = budget_prefix(&self.text, limit).len();
        if let Some(needle) = &self.matched {
            let start = self.text.find(needle)?;
            if start + needle.len() <= len {
                self.text.truncate(len);
                return Some(false);
            }
            let slice = budget_prefix(&self.text[start..], limit);
            if slice.len() < needle.len() {
                return None;
            }
            self.text = slice.to_owned();
            return Some(true);
        }
        self.text.truncate(len);
        Some(false)
    }

    // A fixed per-item cap can cut the condition or exception off a correction.
    // Allow a focused rule or conclusion up to half the session's allocation.
    fn text_budget(&self, allowance: usize, normal: usize) -> usize {
        if matches!(
            self.kind.as_str(),
            "user_update" | "decision" | "earlier_decision" | "pending"
        ) {
            normal.max((allowance / 2).min(240))
        } else {
            normal
        }
    }

    fn repeats(&self, previous: &Self) -> bool {
        self.kind != "user_update"
            && self.origin.is_some()
            && self.origin.map(|t| t.role) == previous.origin.map(|t| t.role)
            && self.kind == previous.kind
            && self.text == previous.text
            && !self.text.starts_with("...")
            && !self.text.ends_with("...")
            && !self.text.ends_with('…')
    }

    fn title(&self) -> &'static str {
        match self.kind.as_str() {
            "user_update" => "用户修正",
            "user_note" => "用户说明",
            "request" => "最近请求",
            "decision" => "决定",
            "earlier_decision" => "早先决定",
            "pending" => "待核实",
            "reported_done" | "fix" => "助手报告",
            "answer" => "助手答复",
            "path" => "相关文件",
            "commit" => "关联提交",
            "version" => "相关版本",
            "match" => "匹配原文",
            "pitfall" => "注意事项",
            _ => "线索",
        }
    }

    fn label(&self) -> String {
        let label = self.title();
        let reference = self
            .origin
            .map(marker)
            .unwrap_or_else(|| "顺序未知".to_owned());
        format!("- {label} [{reference}] ")
    }
}

#[derive(Serialize)]
struct SessionContext {
    // Meter by the database key, never by its possibly non-unique display mask.
    #[serde(skip)]
    source_id: String,
    session_id: String,
    cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    original_cwd: Option<String>,
    ended_at: String,
    ordered: bool,
    evidence: Vec<Evidence>,
}

impl SessionContext {
    fn heading(&self) -> String {
        let note = if self.ordered {
            ""
        } else {
            " · 消息顺序未知"
        };
        let mut heading = format!("\n## {} · {}{note}\n", self.session_id, self.ended_at);
        if self.original_cwd.is_some() {
            heading.push_str(&format!("手动归属 `{}`\n", self.cwd));
        }
        heading
    }
}

#[derive(Serialize)]
pub struct ContextReport {
    #[serde(flatten)]
    snapshot: IndexSnapshot,
    sessions: Vec<SessionContext>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    folded_sources: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    partial: bool,
}

const PARTIAL: &str = "部分摘录因预算不足未显示。\n";
const DISCLAIMER: &str = "历史对话摘录，未核对当前代码和执行结果。\n";

impl ContextReport {
    /// Sessions with evidence in this budget, excluding heading-only matches.
    pub fn source_ids(&self) -> Vec<&str> {
        self.sessions
            .iter()
            .filter(|s| !s.evidence.is_empty())
            .map(|s| s.source_id.as_str())
            .collect()
    }

    /// Match only evidence in the requested session, never another session's
    /// text or a heading, path or notice in the formatted report.
    pub fn contains_evidence(&self, session_id: &str, needle: &str) -> bool {
        self.sessions.iter().any(|session| {
            session.source_id == session_id
                && session.evidence.iter().any(|e| e.text.contains(needle))
        })
    }

    pub fn render(&self, max_tokens: usize) -> String {
        let mut body = self.snapshot.notice();
        if self.sessions.is_empty() {
            body.push_str("当前项目和筛选条件下没有匹配的会话。\n");
        } else {
            body.push_str(DISCLAIMER);
            for session in &self.sessions {
                body.push_str(&session.heading());
                for item in &session.evidence {
                    body.push_str(&item.label());
                    body.push_str(&item.text);
                    body.push('\n');
                }
            }
        }
        for id in &self.folded_sources {
            body.push_str(&folded_note(id));
        }
        if self.partial && est_tokens(&body) + est_tokens(PARTIAL) <= max_tokens {
            body.push_str(PARTIAL);
        }
        enforce_token_budget(&body, max_tokens)
    }
}

fn folded_note(id: &str) -> String {
    format!("重复摘录另见 {id}\n")
}

// Search offsets are characters. Allocate context in estimated tokens, keeping
// a third of the spare window before the match and the rest after it.
fn match_excerpt(hit: &SourceMatch<'_>, budget: usize) -> String {
    let full = hit.excerpt(340.max(hit.length));
    if est_tokens(&full) <= budget {
        return full;
    }
    let start = hit
        .text
        .char_indices()
        .nth(hit.start)
        .map_or(hit.text.len(), |(i, _)| i);
    let after = &hit.text[start..];
    let anchor = after
        .char_indices()
        .nth(hit.length)
        .map_or(after.len(), |(i, _)| i);
    let margin = budget.saturating_sub(est_tokens(&after[..anchor]) + 2);
    let before: String = hit.text[..start].chars().rev().take(340).collect();
    let lead = budget_prefix(&before, margin / 3).len();
    let lo = start - lead;
    let prefix = if lo > 0 { "..." } else { "" };
    let room = budget.saturating_sub(est_tokens(prefix) + 1);
    let body = budget_prefix(&hit.text[lo..], room);
    let suffix = if lo + body.len() < hit.text.len() {
        "..."
    } else {
        ""
    };
    format!("{prefix}{body}{suffix}")
}

// "ThetaRead timeout" and "ThetaRead 的 retry" can both name fields
// in "ThetaRead 的 timeout/retry". Require every identifier in the request.
fn request_matches(request: &str, query: &str) -> bool {
    let query = super::decisions::field_topic(query);
    if query.is_empty() {
        return false;
    }
    request.to_lowercase().contains(query)
        || (query.bytes().any(|b| b.is_ascii_alphanumeric())
            && query
                .split('的')
                .flat_map(str::split_whitespace)
                .all(|part| {
                    part.is_ascii() && super::decisions::contains_identifier(request, part)
                }))
}

fn candidates(
    s: &StoredSession,
    rec: &SourceRecordRow,
    terms: &[String],
    match_budget: usize,
) -> Vec<Evidence> {
    let mut items = Vec::<Evidence>::new();
    let mut matched = None;
    let mut push = |kind: &str, origin: Option<Turn>, text: &str| {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if let Some(existing) = items
            .iter_mut()
            .find(|e| e.origin == origin && e.text == text)
        {
            // A verbatim match may also be a structured conclusion.
            if matches!(existing.kind.as_str(), "match" | "answer")
                && matches!(kind, "decision" | "earlier_decision" | "pending")
            {
                existing.kind = kind.to_owned();
            }
            return;
        }
        items.push(Evidence {
            request: None,
            matched: None,
            kind: kind.to_owned(),
            origin,
            text: Redactor::redact_inplace(&clip_str(text, 560)),
        });
    };
    let conclusions = &s.conclusions;
    // Preserve newest-first order for ties, but do not spend a small context
    // budget on a different topic before showing a matching correction.
    let mut updates: Vec<_> = conclusions
        .iter()
        .filter(|c| c.kind == "user_update")
        .collect();
    if let Some(query) = terms.first() {
        updates.sort_by_cached_key(|c| {
            let text = c.text.to_lowercase();
            std::cmp::Reverse((
                text.contains(query),
                terms.iter().filter(|t| text.contains(*t)).count(),
            ))
        });
    }
    for c in updates {
        push(&c.kind, c.origin, &c.text);
    }
    let last = |role| {
        rec.timeline
            .iter()
            .rev()
            .copied()
            .find(|t| t.role == role && t.phase != Phase::Commentary)
    };
    // A later, unrelated task is not the answer to the matched question.
    // A response that does not repeat the terms can still qualify through
    // reply_after above when the exchange is known.
    let on_topic = |txt: &&str| {
        if terms.is_empty() {
            return true;
        }
        let lower = txt.to_lowercase();
        terms.iter().any(|term| lower.contains(term))
    };
    if let Some(t) = last(Role::Prompt) {
        if let Some(txt) = message(rec, t).filter(on_topic) {
            push("request", Some(t), txt);
        }
    }
    if !terms.is_empty() {
        let artifacts = super::requested_artifacts(rec, terms, 3);
        for (kind, hit) in &artifacts {
            let origin = locate(rec, hit).map(|i| rec.timeline[i]);
            push(kind, origin, &hit.value());
        }
        if artifacts.is_empty() {
            if let Some(hit) = super::text_matches(rec, terms, 1).first() {
                let pos = locate(rec, hit);
                let origin = pos.map(|i| rec.timeline[i]);
                // Centre the excerpt before sealing its reference. A prefix
                // cut on the original 340 characters can lose the match itself.
                let excerpt = match_excerpt(hit, match_budget);
                push("match", origin, &excerpt);
                matched = Some((origin, hit.value()));
                if let Some(i) = pos.and_then(|i| reply_after(rec, i)) {
                    let reply = rec.timeline[i];
                    if let Some(txt) = message(rec, reply) {
                        push("answer", Some(reply), txt);
                    }
                }
            }
        }
        // A decision or caveat that addresses the question has priority over
        // generic completion notices and lists of files or commits.
        if let Some((_, c)) = conclusions
            .iter()
            .filter(|c| !matches!(c.kind.as_str(), "user_update" | "reported_done"))
            .filter_map(|c| {
                let text = c.text.to_lowercase();
                let matches = terms.iter().filter(|term| text.contains(*term)).count();
                (matches >= 2 || text.contains(&terms[0])).then_some((matches, c))
            })
            .rev()
            .max_by_key(|(matches, _)| *matches)
        {
            push(&c.kind, c.origin, &c.text);
        }
    }
    // Give each category space before repeating any one kind of evidence.
    for kind in [
        "decision",
        "pending",
        "reported_done",
        "fix",
        "earlier_decision",
    ] {
        if let Some(c) = conclusions.iter().find(|c| c.kind == kind) {
            push(kind, c.origin, &c.text);
        }
    }
    let generic = terms
        .first()
        .is_none_or(|q| super::artifacts::requested(q).is_empty());
    for kind in ["commit", "path"].into_iter().filter(|_| generic) {
        for a in s.artifacts.iter().filter(|a| a.kind == kind).take(2) {
            let origin = rec
                .timeline
                .iter()
                .rev()
                .find(|&&turn| message(rec, turn).is_some_and(|m| m.contains(&a.value)));
            if origin.is_some() || rec.timeline.is_empty() {
                push(kind, origin.copied(), &a.value);
            }
        }
    }
    if let Some(t) = last(Role::Assistant) {
        if let Some(txt) = message(rec, t).filter(on_topic) {
            push("answer", Some(t), txt);
        }
    }
    for c in conclusions {
        push(&c.kind, c.origin, &c.text);
    }
    if rec.timeline.is_empty() {
        if let Some(prompt) = rec.prompts.last().map(String::as_str).filter(on_topic) {
            push("request", None, prompt);
        }
        if let Some(answer) = rec.asst.last().map(String::as_str).filter(on_topic) {
            push("answer", None, answer);
        }
    }
    if let Some(query) = terms.first() {
        let links = super::decisions::corrections(rec);
        // An acknowledgement can itself become a decision or a completion
        // record. Give it the same field scope as its preceding correction.
        let mut reply_to = BTreeMap::new();
        if !links.is_empty() {
            let mut owner = None;
            for turn in &rec.timeline {
                match turn.role {
                    Role::Prompt => owner = links.get(&turn.index),
                    Role::Assistant => {
                        if let Some(link) = owner {
                            reply_to.insert(turn.index, link);
                        }
                    }
                }
            }
        }
        items.retain_mut(|item| {
            // Deduplication can keep the request or decision label instead
            // of "match". The anchor belongs to the source turn either way.
            if let Some((origin, needle)) = &matched {
                if (item.kind == "match" || (origin.is_some() && item.origin == *origin))
                    && item.text.contains(needle)
                {
                    item.matched = Some(needle.clone());
                }
            }
            if item.kind == "match" && item.matched.is_none() {
                return false;
            }
            let Some(turn) = item.origin else {
                return true;
            };
            let link = match turn.role {
                Role::Prompt => links.get(&turn.index),
                Role::Assistant => reply_to.get(&turn.index).copied(),
            };
            let Some(link) = link else {
                return true;
            };
            let request = &rec.prompts[link.request];
            if !link.applies(query, request) {
                // A literal reply can be relevant on its own even when the
                // request won the single match slot. Reject partial names.
                return turn.role == Role::Assistant
                    && item.text.to_lowercase().contains(query)
                    && query.split_whitespace().all(|part| {
                        !part.is_ascii() || super::decisions::contains_identifier(&item.text, part)
                    });
            }
            if turn.role == Role::Prompt && item.kind == "user_update" {
                item.request = Some(link.request);
            }
            true
        });
        // A correction to a different subject is still useful history but
        // must not displace a literal answer in a tight budget.
        items.sort_by_cached_key(|item| {
            let lower = item.text.to_lowercase();
            let focused = lower.contains(query)
                || matches!(item.kind.as_str(), "match" | "answer")
                || item
                    .corrected_request(rec)
                    .is_some_and(|prev| request_matches(prev, query));
            let related = focused || terms.iter().any(|term| lower.contains(term));
            (
                !related,
                !focused,
                match item.kind.as_str() {
                    "user_update" => 0,
                    "decision" | "pending" => 1,
                    _ => 2,
                },
                std::cmp::Reverse(
                    item.origin
                        .filter(|_| item.kind == "user_update")
                        .map(|t| t.index),
                ),
            )
        });
    }
    items
}

/// An incidental word must not promote a different project's feature over
/// the requested identifier. Count translations as one concept here too.
pub(super) fn latest_update(s: &StoredSession, groups: &[QueryConcept], raw: &str) -> Option<i64> {
    s.conclusions
        .iter()
        .filter(|c| c.kind == "user_update")
        .filter_map(|c| {
            let text = c.text.to_lowercase();
            let mut matched = 0;
            for g in groups {
                let present = g.matches(&text);
                if g.exact_symbol && !present {
                    return None;
                }
                matched += usize::from(present);
            }
            let relevant = if groups.is_empty() {
                text.contains(raw)
            } else {
                matched >= groups.len().min(2)
            };
            relevant.then(|| (c.origin.and_then(|t| t.ts).unwrap_or(s.end) * 1000.) as i64)
        })
        .max()
}

/// The read lock spans the ranking query, snapshot and all evidence lookups.
/// A missing project hit never causes a second, unscoped search.
fn context_selection(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
) -> Result<(KbReadLock, Vec<SearchHit>, Vec<String>, IndexSnapshot)> {
    ensure!(
        opts.cwd.as_deref().is_some_and(|s| !s.trim().is_empty()),
        "cwd is required"
    );
    ensure!(
        (1..=8).contains(&opts.limit),
        "limit must be between 1 and 8"
    );
    ensure!(budget > 0, "max_tokens must be positive");
    let lock = KbReadLock::acquire(root)?;
    let page = search(cfg, root, opts, super::SearchMode::Context)?;
    let query: String = opts.query.trim().chars().take(512).collect();
    // Match the same literal phrase in candidates and brief anchors, even
    // when the question ends in punctuation. Keep the original search intact.
    let topic = super::decisions::field_topic(&query);
    let raw = if topic.is_empty() { &query } else { topic };
    let terms = collect_search_terms(&raw.to_lowercase(), &page.primary, &page.synonyms);
    let snapshot = IndexSnapshot::read(cfg, root)?;
    Ok((lock, page.hits, terms, snapshot))
}

pub fn project_context(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
) -> Result<ContextReport> {
    let (_lock, hits, terms, snapshot) = context_selection(cfg, root, opts, budget)?;
    let mut left = budget.saturating_sub(est_tokens(&snapshot.notice()) + est_tokens(DISCLAIMER));
    let mut sessions: Vec<SessionContext> = Vec::new();
    let mut folded_sources = Vec::new();
    let mut partial = false;
    let db = Database::open_readonly(root)?;
    let n = hits.len();
    for (idx, hit) in hits.into_iter().enumerate() {
        let Some(s) = db.get_session_by_id_or_prefix(&hit.canonical_id)? else {
            continue;
        };
        let Some(rec) = db.load_winning_source_record(&hit.canonical_id)? else {
            continue;
        };
        let mut session = SessionContext {
            session_id: crate::recall::reference::display_id(&hit.canonical_id),
            source_id: hit.canonical_id,
            cwd: hit.cwd,
            original_cwd: hit.original_cwd,
            ended_at: format_ymdhms(hit.end),
            ordered: !rec.timeline.is_empty(),
            evidence: Vec::new(),
        };
        // Reserve space for the other sessions, but let the first match use
        // more than an equal share, and return unused space to the next one.
        let allowance = left.min((left / (n - idx)).max(left / 2).max(150));
        let mut room = allowance.saturating_sub(est_tokens(&session.heading()));
        let normal = (allowance / 5).clamp(42, 240);
        let mut folded = false;
        let mut omitted = false;
        for mut item in candidates(&s, &rec, &terms, normal) {
            if sessions.iter().any(|previous| {
                previous.cwd == session.cwd && previous.evidence.iter().any(|e| item.repeats(e))
            }) {
                folded = true;
                continue;
            }
            let overhead = est_tokens(&item.label()) + 1;
            let available = room.saturating_sub(overhead);
            let limit = available.min(item.text_budget(allowance, normal));
            if est_tokens(&item.text) > limit {
                if (available < 6 && item.matched.is_none())
                    || item.shorten(limit.saturating_sub(1)).is_none()
                {
                    omitted = true;
                    continue;
                }
                item.text.push('…');
            }
            room = room.saturating_sub(overhead + est_tokens(&item.text));
            session.evidence.push(item);
        }
        // Do not charge a heading for a fully folded session. Retain the
        // first heading in JSON when even one quote would exceed the budget.
        if session.evidence.is_empty() && !sessions.is_empty() {
            if omitted {
                partial = true;
            } else if folded {
                let cost = est_tokens(&folded_note(&session.session_id));
                if cost <= left {
                    left -= cost;
                    folded_sources.push(session.session_id);
                }
            }
            continue;
        }
        left -= allowance - room;
        sessions.push(session);
    }
    Ok(ContextReport {
        snapshot,
        sessions,
        folded_sources,
        partial,
    })
}
