//! A project handoff built from the same scoped candidates as ordinary context.
//! Keep current observations separate from historical, directly openable quotes.
use super::{
    candidates, context_selection, message, Evidence, IndexSnapshot, SearchOptions, Tokenizer,
};
use crate::config::Config;
use crate::db::{Database, SourceRecordRow};
use crate::extract::{budget_prefix, est_tokens, sentence_spans};
use crate::inspect::{self, Snapshot};
use crate::memory::Record;
use crate::model::{Phase, Role, Turn};
use crate::recall::{
    decisions::relevant,
    memories::{normalize, FoldedQuotes},
    reference::seal,
    Workspace,
};
use crate::redact::Redactor;
use anyhow::{Context, Result};
use chrono::{Local, TimeZone};
use regex::{Regex, RegexSet};
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

// Apply the same exclusions to repeated corrections and durable statements.
pub(in crate::recall) fn direct_statement(text: &str) -> bool {
    static SKIP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)[?？\r\n]|^[>"'“「『]|(?:吗|么|呢)[。！]?$|是否|要不要|能不能|可不可以|这次|这轮|本次|临时|暂时|举例|示例|例如|比如|假设|如果|不用记|不要记|不必记|无需记|忘掉|忘记|(?:^|\b)(?:example|if|this time|for now|temporarily|forget)\b"#).unwrap()
    });
    (4..=360).contains(&text.chars().take(361).count())
        && !text.contains('`')
        && !SKIP.is_match(text)
}

/// A short, direct user statement can suggest a durable memory. These are
/// leads for manual review only. Never apply a candidate as an instruction.
pub fn candidate_kind(text: &str) -> Option<&'static str> {
    static DURABLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)以后|今后|往后|始终|长期|一直|默认|每次|每当|一律|保持手动|继续(?:保持|使用|保留|沿用)|务必|必须|禁止|不得|不允许|只允许|请记住|记住这|项目约定|我(?:的)?(?:更)?(?:偏好|喜欢|习惯|不喜欢)|\b(?:always|never|from now on|by default|each time|every time|i prefer|keep using|remember that|must)\b").unwrap()
    });
    static BACKGROUND: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:项目|仓库|工具).{0,20}(?:个人(?:自用|使用)|自己(?:在)?用|自用|主要用于|长期用于|仅供|面向)|\b(?:project|repository|tool) is (?:only )?for (?:my )?personal use\b").unwrap()
    });
    static CATEGORIES: LazyLock<RegexSet> = LazyLock::new(|| {
        RegexSet::new([
            r"(?i)踩坑|教训|曾经|曾导致|会导致|会丢失|防止|避免|\b(?:pitfall|avoid|causes?)\b",
            r"(?i)偏好|喜欢|习惯|回复|回答|请用中文|请用英文|\b(?:i prefer|reply|respond)\b",
            r"(?i)每次|每当|流程|先.{1,32}再|(?:提交|修改|改完|构建|测试|完成)(?:后|前)|\b(?:each time|every time|after|before|workflow)\b",
            r"(?i)始终|一律|务必|必须|禁止|不得|不允许|只允许|\b(?:never|must|always)\b",
            r"(?i)决定|采用|使用|选用|保留|沿用|改用|选型|\b(?:use|using|adopt|decided|retain)\b",
        ]).unwrap()
    });
    let text = text.trim();
    if !direct_statement(text) {
        return None;
    }
    if BACKGROUND.is_match(text) {
        return Some("background");
    }
    if !DURABLE.is_match(text) {
        return None;
    }
    Some(match CATEGORIES.matches(text).iter().next() {
        Some(0) => "pitfall",
        Some(1) => "preference",
        Some(2) => "workflow",
        Some(4) => "decision",
        _ => "rule",
    })
}

// The last prompt alone often omits a standing constraint. Look at recent
// direct user messages without interpreting pasted code or quoted text.
fn user_notes(rec: &SourceRecordRow, matches: &impl Fn(&str) -> bool) -> Vec<Evidence> {
    let mut notes = Vec::new();
    for (index, text) in rec.prompts.iter().enumerate().rev().take(16) {
        if text.contains("```") || text.contains("~~~") {
            continue;
        }
        let origin = rec
            .timeline
            .iter()
            .find(|t| t.role == Role::Prompt && t.index == index);
        for (_, sentence) in sentence_spans(text).into_iter().rev() {
            if candidate_kind(sentence).is_none() || !matches(sentence) {
                continue;
            }
            notes.push(Evidence {
                request: None,
                matched: None,
                kind: "user_note".to_owned(),
                origin: origin.copied(),
                text: Redactor::redact_inplace(sentence),
            });
            if notes.len() == 2 {
                return notes;
            }
        }
    }
    notes
}

#[derive(Serialize)]
pub struct ProjectBrief {
    #[serde(flatten)]
    snapshot: IndexSnapshot,
    current: Option<Snapshot>,
    selected_sessions: usize,
    items: Vec<BriefItem>,
    truncated: bool,
}

#[derive(Serialize)]
struct BriefItem {
    #[serde(flatten)]
    evidence: Evidence,
    #[serde(skip)]
    source_id: String,
    session_id: String,
    date: Option<String>,
    ordered: bool,
    reference: String,
    #[serde(skip)]
    match_reference: Option<String>,
    clipped: bool,
}

impl BriefItem {
    fn category(&self) -> u8 {
        match self.evidence.kind.as_str() {
            "user_update" | "user_note" => 0,
            "pending" => 1,
            "decision" => 2,
            "reported_done" | "fix" => 3,
            "request" => 4,
            "commit" | "path" | "version" => 5,
            "pitfall" | "finding" => 6,
            "answer" | "match" => 7,
            _ => 8,
        }
    }

    fn prefix(&self) -> String {
        let date = self.date.as_deref().unwrap_or(if self.ordered {
            "时间未知"
        } else {
            "时间和顺序未知"
        });
        format!(
            "- {} [{date} · {} · {}] ",
            self.evidence.title(),
            self.session_id,
            self.reference,
        )
    }

    fn line(&self) -> String {
        let tail = if self.clipped { "…" } else { "" };
        format!("{}{}{tail}\n", self.prefix(), self.evidence.text)
    }
}

const PARTIAL: &str = "部分历史未显示。\n";

impl ProjectBrief {
    /// Count each quoted session once, regardless of the number of references.
    pub fn source_ids(&self) -> Vec<&str> {
        let mut ids = Vec::new();
        for item in &self.items {
            let id = item.source_id.as_str();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    fn header(&self, empty: bool) -> String {
        let mut body = self.snapshot.notice();
        if let Some(current) = &self.current {
            body.push_str(&current.render());
        }
        body.push_str(if empty {
            "当前范围内没有匹配的可引用历史记录。\n"
        } else {
            "历史摘录，尚未核对当前实现和验证结果。\n"
        });
        body
    }

    /// Never return half of a reference or an unattributed quote, even if a
    /// caller re-renders the brief with a smaller budget.
    pub fn render(&self, max_tokens: usize) -> String {
        let mut body = self.header(self.items.is_empty() && !self.truncated);
        if est_tokens(&body) > max_tokens {
            return budget_prefix("预算不足，请增加 max_tokens。", max_tokens).to_owned();
        }
        let mut left = max_tokens.saturating_sub(est_tokens(&body));
        let mut partial = self.truncated;
        for item in &self.items {
            let line = item.line();
            let cost = est_tokens(&line);
            if cost + est_tokens(PARTIAL) > left {
                partial = true;
                break;
            }
            body.push_str(&line);
            left -= cost;
        }
        if partial && left >= est_tokens(PARTIAL) {
            body.push_str(PARTIAL);
        }
        body
    }
}

// With no timeline, locate an actual matching role/index but do not infer
// dates, adjacency or ordering from independent prompt and reply arrays.
fn unordered_origin(rec: &SourceRecordRow, kind: &str, quote: &str) -> Option<Turn> {
    let assistant = || {
        rec.asst
            .iter()
            .rposition(|text| text.contains(quote))
            .map(|i| Turn::assistant(i, None))
    };
    let prompt = || {
        rec.prompts
            .iter()
            .rposition(|text| text.contains(quote))
            .map(|i| Turn::prompt(i, None))
    };
    match kind {
        "request" | "user_note" => prompt(),
        "path" | "commit" | "version" | "match" => assistant().or_else(prompt),
        _ => assistant(),
    }
}

fn anchor(
    rec: &SourceRecordRow,
    mut evidence: Evidence,
    matches: &impl Fn(&str) -> bool,
    hidden: &HashSet<&str>,
) -> Option<BriefItem> {
    let mut quote = evidence.text.as_str();
    if evidence.kind == "match" {
        quote = quote.strip_prefix("...").unwrap_or(quote);
    }
    let clipped = quote.ends_with("...");
    quote = quote.strip_suffix("...").unwrap_or(quote).trim();
    if quote.is_empty() {
        return None;
    }
    let turn = match evidence.origin {
        Some(t) if rec.timeline.is_empty() => Turn { ts: None, ..t },
        Some(t) => *rec
            .timeline
            .iter()
            .find(|entry| entry.role == t.role && entry.index == t.index)?,
        None if rec.timeline.is_empty() => unordered_origin(rec, &evidence.kind, quote)?,
        None => return None,
    };
    let text = message(rec, turn)?;
    if turn.phase == Phase::Commentary || text.starts_with("[external_agent_tool_") {
        return None;
    }
    let mut byte = text.find(quote)?;
    if turn.role == Role::Prompt && !hidden.is_empty() {
        // A request or search excerpt may overlap the same sentence as a
        // user note. Keep unrelated instructions verbatim with their own
        // offset, never join text from opposite sides of a folded sentence.
        let folded = |s: &str| hidden.contains(normalize(s).as_str());
        if folded(text) || folded(quote) {
            return None;
        }
        let end = byte + quote.len();
        let start = byte;
        let spans = sentence_spans(text);
        let overlap = |(pos, s): &(usize, &str)| *pos < end && start < pos + s.len();
        if spans
            .iter()
            .filter(|span| overlap(span))
            .any(|(_, s)| folded(s))
        {
            (byte, quote) = spans
                .into_iter()
                .filter(|(pos, s)| *pos >= start && pos + s.len() <= end)
                .find(|(_, s)| !folded(s) && matches(s))?;
        }
    }
    // A short, unambiguous correction can refer to the preceding request.
    // Replies and artifacts otherwise stay within a single exchange.
    if !matches(quote) && !evidence.corrected_request(rec).is_some_and(matches) {
        let artifact = matches!(evidence.kind.as_str(), "commit" | "path" | "version");
        if !(artifact && matches(text)) {
            let pos = rec.timeline.iter().position(|t| *t == turn)?;
            let prompt = rec.timeline[..pos]
                .iter()
                .rfind(|t| t.role == Role::Prompt)?;
            if turn.role != Role::Assistant || !matches(message(rec, *prompt)?) {
                return None;
            }
        }
    }
    let offset = text[..byte].chars().count();
    let location = format!("{} #{} @ char {offset}", turn.label(), turn.index);
    // Seal the fallback while the source is available. Only the approved
    // quote can supply an alternate position, never a hidden sentence.
    let match_reference = if let Some(needle) = &evidence.matched {
        let start = quote.find(needle)?;
        (start > 0).then(|| {
            let offset = offset + quote[..start].chars().count();
            let position = format!("{} #{} @ char {offset}", turn.label(), turn.index);
            seal(&rec.canonical_id, &position, text)
        })
    } else {
        None
    };
    let date = turn
        .ts
        .filter(|t| t.is_finite() && *t > 0.)
        .and_then(|t| Local.timestamp_opt(t as i64, 0).single())
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string());
    evidence.text = quote.to_owned();
    evidence.origin = Some(turn);
    Some(BriefItem {
        evidence,
        date,
        ordered: !rec.timeline.is_empty(),
        source_id: rec.canonical_id.clone(),
        session_id: crate::recall::reference::display_id(&rec.canonical_id),
        reference: seal(&rec.canonical_id, &location, text),
        match_reference,
        clipped,
    })
}

pub fn project_brief(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
) -> Result<ProjectBrief> {
    brief_with_memories(cfg, root, opts, budget, None)
}

pub(in crate::recall) fn brief_with_memories(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
    records: Option<&[Record]>,
) -> Result<ProjectBrief> {
    let (lock, hits, terms, snapshot) = context_selection(cfg, root, opts, budget)?;
    let groups = if terms.is_empty() {
        Vec::new()
    } else {
        let tokenizer = Tokenizer::new(&cfg.domain_words, &cfg.synonyms);
        tokenizer.concepts(&tokenizer.expand_query(&opts.query), opts.use_synonyms)
    };
    let matches = |text: &str| terms.first().is_none_or(|raw| relevant(&groups, raw, text));
    let db = Database::open_snapshot(root, &lock)?;
    let folded = match records {
        Some(records) => FoldedQuotes::from_records(&db, records)?,
        None => FoldedQuotes::load(cfg, root, &db, opts.cwd.as_deref().unwrap())?,
    };
    let mut quotes = Vec::new();
    let normal = (budget / 6).clamp(40, 160);
    for hit in &hits {
        let Some(session) = db.get_session_by_id_or_prefix(&hit.canonical_id)? else {
            continue;
        };
        let Some(rec) = db.load_winning_source_record(&hit.canonical_id)? else {
            continue;
        };
        let hidden = folded.in_project(cfg, &hit.cwd);
        quotes.extend(
            candidates(&session, &rec, &terms, normal)
                .into_iter()
                .chain(user_notes(&rec, &|s| {
                    matches(s) && (hidden.is_empty() || !hidden.contains(normalize(s).as_str()))
                }))
                .filter_map(|e| anchor(&rec, e, &matches, &hidden))
                .map(|item| (&hit.cwd, item)),
        );
    }
    drop(db);
    drop(lock);

    // Give each kind of evidence a turn before spending the rest of a small
    // budget on repetitions of a frequent category. Keep the newest duplicate.
    quotes.sort_by_key(|(_, item)| {
        let time = item
            .evidence
            .origin
            .and_then(|t| t.ts)
            .map(|ts| (ts * 1000.) as i64);
        (
            item.category(),
            item.evidence.kind != "user_update",
            Reverse(time),
        )
    });
    let mut seen = HashSet::new();
    let mut counts = BTreeMap::new();
    let mut ranked = Vec::new();
    for (cwd, item) in quotes {
        let user = item.evidence.origin.is_some_and(|t| t.role == Role::Prompt);
        // Equal prefixes are not evidence that the rest of a statement agrees.
        if !item.clipped && !seen.insert((cwd, user, item.evidence.text.clone())) {
            continue;
        }
        let count = counts.entry(item.category()).or_insert(0);
        ranked.push((*count, item));
        *count += 1;
    }
    ranked.sort_by_key(|(round, _)| *round);

    // A path fragment or multi-root alias can select historical records,
    // but cannot identify a local checkout to inspect.
    let current = opts
        .cwd
        .as_deref()
        .and_then(|cwd| match Workspace::new(cfg, cwd) {
            Workspace::Roots(roots) if roots.len() == 1 => inspect::snapshot(cfg, &roots[0]),
            _ => None,
        });
    let mut report = ProjectBrief {
        snapshot,
        current,
        selected_sessions: hits.len(),
        items: Vec::new(),
        truncated: false,
    };
    let mut left =
        budget.saturating_sub(est_tokens(&report.header(ranked.is_empty())) + est_tokens(PARTIAL));
    for (_, mut item) in ranked {
        let available = left.saturating_sub(est_tokens(&item.prefix()) + 2);
        let limit = available.min(item.evidence.text_budget(budget, normal));
        let cost = est_tokens(&item.evidence.text);
        if limit < cost.min(12) && item.evidence.matched.is_none() {
            report.truncated = true;
            continue;
        }
        if cost > limit {
            let Some(moved) = item.evidence.shorten(limit) else {
                report.truncated = true;
                continue;
            };
            if moved {
                item.reference = item
                    .match_reference
                    .take()
                    .context("missing match reference")?;
            }
            item.clipped = true;
        }
        let cost = est_tokens(&item.line());
        if cost > left {
            report.truncated = true;
            continue;
        }
        left -= cost;
        report.items.push(item);
    }
    Ok(report)
}
