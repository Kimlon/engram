//! Summarize the filtered, fully resolved inbox. Samples must not feed back
//! into grouping, change detection, personal marks or checkpoint saves.
use super::super::{Event, StatusItem, MAX_CLI_TOKENS, MAX_MCP_TOKENS};
use super::marks::digest;
use super::{
    marks::ReviewReason, ChangeReason, DecisionReport, DecisionStatus, EvidenceStats, InboxId,
    InboxUpdate, Kind,
};
use crate::extract::est_tokens;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

const MAX_ATTENTION: usize = 8;
const HELP: &str = "用 --item 加事项 ID 展开，去掉 --summary 查看完整清单。\n";

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnshownReason {
    Budget,
    OtherEvidence,
    AttentionLimit,
}

#[derive(Serialize)]
pub struct UnshownTerm {
    pub position: usize,
    pub reason: UnshownReason,
    pub item_id: InboxId,
}

#[derive(Default, Serialize)]
pub struct InboxSummary {
    pub shown_items: usize,
    pub omitted_items: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_for_terms: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unshown_terms: Vec<UnshownTerm>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_max_tokens: Option<usize>,
    pub attention_items: usize,
    pub review_items: usize,
    pub new_pending: usize,
    pub user_update: usize,
    pub due: usize,
}

impl InboxSummary {
    pub(in crate::recall::decisions) fn notice(&self) -> String {
        let mut text = "待办摘要".to_owned();
        if self.attention_items != 0 {
            text.push_str(&format!(
                " · 优先核对 {} 项（需复查 {}，新增待核实记录 {}，更正提醒 {}，到期 {}，分类可重叠）",
                self.attention_items, self.review_items, self.new_pending, self.user_update, self.due,
            ));
        }
        text.push_str(&format!(
            "。选取 {} 项，每项列一条原文引用，另有 {} 项未列出。{HELP}",
            self.shown_items, self.omitted_items,
        ));
        text
    }

    // Guidance must never displace a citation or change the retry budget.
    pub(in crate::recall::decisions) fn explain(&self, text: &mut String, budget: usize) {
        if self.unshown_terms.is_empty() {
            return;
        }
        let mut note = String::new();
        for (reason, label) in [
            (UnshownReason::Budget, "预算不足"),
            (UnshownReason::OtherEvidence, "同一事项已引用其他证据"),
            (UnshownReason::AttentionLimit, "优先项已达上限"),
        ] {
            let positions: Vec<_> = self
                .unshown_terms
                .iter()
                .filter(|t| t.reason == reason)
                .map(|t| format!("#{}", t.position))
                .collect();
            if !positions.is_empty() {
                note.push_str(&format!("{} {label}。", positions.join(" ")));
            }
        }
        let mut advice = note.clone();
        let mut brief = note.clone();
        if let Some(n) = self.suggested_max_tokens {
            let cli = if n > MAX_MCP_TOKENS { "仅 CLI " } else { "" };
            let hint = format!("{cli}可试 --max-tokens {n}。");
            advice.push_str(&hint);
            brief = format!("预算不足。{hint}");
        }
        let mut detail = advice.clone();
        let mut shown = Vec::new();
        for term in &self.unshown_terms {
            if term.reason == UnshownReason::Budget && self.suggested_max_tokens.is_some() {
                continue;
            }
            if !shown.contains(&&term.item_id) {
                shown.push(&term.item_id);
                detail.push_str(&format!(
                    "\n#{} 去掉 --summary，用 --item {} 查看原文。",
                    term.position, term.item_id
                ));
            }
        }
        let used = est_tokens(text);
        for message in [detail, advice, brief, note] {
            let line = format!("{message}\n");
            let cost = est_tokens(&line);
            if used + cost <= budget {
                text.push_str(&line);
                return;
            }
            if used + cost <= budget + est_tokens(HELP).saturating_sub(1) {
                *text = text.replacen(HELP, &line, 1);
                return;
            }
        }
    }

    // A previously marked item can have both a reminder and a new event.
    // Count it once in the priority total, even when two reasons apply.
    fn count(&mut self, info: &InboxUpdate) -> [bool; 3] {
        let due = matches!(info.review_reason, Some(ReviewReason::Due))
            || info.change_reason == Some(ChangeReason::Due);
        let pending = matches!(info.review_reason, Some(ReviewReason::NewPending))
            || info.change_reason == Some(ChangeReason::NewPending);
        let update = matches!(info.review_reason, Some(ReviewReason::UserUpdate))
            || info.change_reason == Some(ChangeReason::UserUpdate);
        self.due += usize::from(due);
        self.new_pending += usize::from(pending);
        self.user_update += usize::from(update);
        self.review_items += usize::from(info.needs_review);
        self.attention_items += usize::from(due || pending || update);
        [due, pending, update]
    }
}

// A backfill may predate an identical, already acknowledged statement.
// Cite the actual trigger first, then the evidence for the resolved status.
fn representative(item: &StatusItem, events: &[Event]) -> usize {
    let info = item.inbox.as_ref().unwrap();
    let latest = || item.evidence.iter().copied().rev();
    // All quotes of a new item are fresh. A design decision after a
    // failure, for example, is not the evidence for an outstanding check.
    if info.change_reason != Some(ChangeReason::NewItem) {
        if let Some(i) = latest().find(|&i| events[i].since_checkpoint == Some(true)) {
            return i;
        }
    }
    if let Some(hash) = &info.review_reference {
        if let Some(i) = latest().find(|&i| digest(&[&events[i].reference]) == *hash) {
            return i;
        }
    }
    let status_kind = match item.status {
        DecisionStatus::Pending => Some(Kind::Pending),
        DecisionStatus::Changed => Some(Kind::UserUpdate),
        DecisionStatus::ReportedDone => Some(Kind::Implementation),
        _ => None,
    };
    latest()
        .find(|&i| Some(events[i].kind) == status_kind)
        .unwrap_or_else(|| *item.evidence.last().unwrap())
}

// Only reduce the evidence after the full group has determined its
// revision, personal flags, change reason, status and position in the list.
fn sample(item: &mut StatusItem, events: &[Event]) -> StatusItem {
    let at = representative(item, events);
    // Keep the trigger when it matches. Otherwise cite the latest actual hit.
    let at = if item.matching_evidence.is_some() && events[at].query_match.is_none() {
        *item
            .evidence
            .iter()
            .rev()
            .find(|&&i| events[i].query_match.is_some())
            .unwrap()
    } else {
        at
    };
    sample_at(item, events, at)
}

fn sample_at(item: &mut StatusItem, events: &[Event], at: usize) -> StatusItem {
    let mut stats = item
        .evidence_stats
        .take()
        .unwrap_or_else(|| EvidenceStats::from_evidence(events, &item.evidence));
    stats.omitted = stats.total - 1;
    StatusItem {
        evidence_stats: Some(stats),
        status: item.status,
        evidence: vec![at],
        inbox: item.inbox.take(),
        preview: None,
        matching_evidence: item.matching_evidence,
        duplicate_preview: false,
    }
}

fn preview(event: &Event) -> String {
    let hit = event.query_match.as_ref();
    let extra = hit
        .into_iter()
        .flat_map(|h| &h.additional)
        .flat_map(|part| std::iter::once('…').chain(part.text.chars()));
    let mut chars = hit
        .map_or(event.text.as_str(), |h| &h.text)
        .chars()
        .chain(extra);
    let mut text: String = chars.by_ref().take(64).collect();
    if hit.is_some_and(|h| h.leading) {
        text.insert(0, '…');
    }
    if hit.map_or(event.clipped, |h| h.trailing) || chars.next().is_some() {
        text.push('…');
    }
    text
}

pub(super) fn compact(report: &mut DecisionReport) {
    let items = report.items.as_mut().unwrap();
    // Detect collisions over the entire list, including across page boundaries.
    let mut first = HashMap::new();
    let mut duplicates = vec![false; items.len()];
    for (i, item) in items.iter_mut().enumerate() {
        *item = sample(item, &report.events);
        let text = item
            .preview
            .insert(preview(&report.events[item.evidence[0]]));
        if let Some(j) = first.insert(text.as_str(), i) {
            duplicates[j] = true;
            duplicates[i] = true;
        }
    }
    for (item, duplicate) in items.iter_mut().zip(duplicates) {
        item.duplicate_preview = duplicate;
    }
    report.retain_items(|_, _| true);
}

pub(super) fn summarize(report: &mut DecisionReport, budget: usize) {
    let any = report
        .coverage
        .as_ref()
        .is_some_and(|c| c.any_term == Some(true));
    let mut summary = InboxSummary {
        added_for_terms: any.then_some(0),
        ..InboxSummary::default()
    };
    let mut first_reason = [None; 3];
    let mut by_status = BTreeMap::new();
    let mut priority = Vec::new();
    let mut ordinary = Vec::new();
    let mut items = report.items.take().unwrap();
    for (i, item) in items.iter().enumerate() {
        let reasons = summary.count(item.inbox.as_ref().unwrap());
        for (first, applies) in first_reason.iter_mut().zip(reasons) {
            if applies {
                first.get_or_insert(i);
            }
        }
        let important = reasons.contains(&true);
        if important && priority.len() < MAX_ATTENTION {
            priority.push(i);
        }
        if any && !important {
            ordinary.push(i);
        }
        // Prefer an alert as a status example when available.
        let slot = by_status.entry(item.status).or_insert((important, i));
        if important && !slot.0 {
            *slot = (true, i);
        }
    }

    // Give each alert type and each status a turn before adding repeats.
    let mut selected = Vec::new();
    for i in first_reason.into_iter().flatten() {
        if !selected.contains(&i) {
            selected.push(i);
        }
    }
    let mut shown_priority = selected.len();
    for (state, (important, i)) in by_status {
        if !selected.iter().any(|&j| items[j].status == state) {
            selected.push(i);
            shown_priority += usize::from(important);
        }
    }
    for i in priority {
        if shown_priority < MAX_ATTENTION && !selected.contains(&i) {
            selected.push(i);
            shown_priority += 1;
        }
    }
    let total = items.len();
    let examples: Vec<_> = selected
        .iter()
        .map(|&index| sample(&mut items[index], &report.events))
        .collect();
    summary.shown_items = examples.len();
    summary.omitted_items = total - examples.len();
    report.items = Some(examples);
    report.summary = Some(summary);

    // Remove only whole examples. No continuation cursor can describe a
    // sample; the retry budget is for this exact set of representatives.
    let costs: Vec<_> = report
        .items
        .as_ref()
        .unwrap()
        .iter()
        .map(|item| est_tokens(&report.item_text(item)))
        .collect();
    let mut body = costs.iter().sum::<usize>();
    // Measure before a cropped page adds a retry notice. Only the unmodified
    // primary examples determine min_tokens; suggested_max_tokens is optional.
    let mut plan = TermPlan::default();
    let mut retry_terms = 0;
    if any && selected.len() < total && !ordinary.is_empty() {
        let full = plan_terms(report, &mut items, &ordinary, body, MAX_CLI_TOKENS);
        if full.required <= budget {
            plan = full;
        } else {
            plan = plan_terms(report, &mut items, &ordinary, body, budget);
            // A smaller budget can choose a different, shorter quote. Never
            // recommend a retry that would lose one of its visible terms.
            if plan.covered != full.covered && plan.covered & !full.covered == 0 {
                retry_terms = full.covered & !plan.covered;
                report.summary.as_mut().unwrap().suggested_max_tokens = Some(full.required);
            }
        }
    }
    loop {
        let needed = est_tokens(&report.status_intro()) + est_tokens(&report.page_notice()) + body;
        if needed <= budget {
            break;
        }
        report.truncated = true;
        report.min_tokens.get_or_insert(needed);
        let summary = report.summary.as_mut().unwrap();
        if summary.shown_items == 0 {
            break;
        }
        summary.shown_items -= 1;
        summary.omitted_items += 1;
        body -= costs[summary.shown_items];
    }
    if any {
        let summary = report.summary.as_mut().unwrap();
        summary.added_for_terms = Some(plan.picks.len());
        summary.shown_items += plan.picks.len();
        summary.omitted_items -= plan.picks.len();
        for (i, at) in plan.picks {
            selected.push(i);
            report
                .items
                .as_mut()
                .unwrap()
                .push(sample_at(&mut items[i], &report.events, at));
        }
        let gaps = unshown_terms(report, &items, &ordinary, &selected, retry_terms);
        report.summary.as_mut().unwrap().unshown_terms = gaps;
    }
    let n = report.summary.as_ref().unwrap().shown_items;
    report.items.as_mut().unwrap().truncate(n);
    report.retain_items(|_, _| true);
}

fn quoted_terms(event: &Event) -> u64 {
    event
        .query_match
        .iter()
        .flat_map(|hit| &hit.term_positions)
        .fold(0, |mask, &pos| mask | (1u64 << (pos - 1)))
}

// Work on the filtered groups before the selected quotes replace their history.
// A dropped representative can be restored, but increasing the budget cannot
// add a second quote from that group or select a ninth alert.
fn unshown_terms(
    report: &DecisionReport,
    items: &[StatusItem],
    ordinary: &[usize],
    selected: &[usize],
    retry_terms: u64,
) -> Vec<UnshownTerm> {
    let examples = report.items.as_ref().unwrap();
    let shown = report.summary.as_ref().unwrap().shown_items;
    let quoted = |item: &StatusItem| quoted_terms(&report.events[item.evidence[0]]);
    let covered = examples[..shown].iter().map(quoted).fold(0, |a, b| a | b);
    let counts = &report.coverage.as_ref().unwrap().term_counts;
    let mut gaps = Vec::new();
    for term in counts {
        let bit = 1u64 << (term.position - 1);
        if term.items == 0 || covered & bit != 0 {
            continue;
        }
        let matches = |&i: &usize| {
            items[i]
                .evidence
                .iter()
                .any(|&at| quoted_terms(&report.events[at]) & bit != 0)
        };
        let (reason, row) =
            if let Some(row) = examples[shown..].iter().find(|row| quoted(row) & bit != 0) {
                (UnshownReason::Budget, row)
            } else if let Some(&i) = ordinary
                .iter()
                .find(|&&i| items[i].inbox.is_some() && matches(&i))
            {
                (UnshownReason::Budget, &items[i])
            } else if let Some(index) = selected.iter().position(matches) {
                // A longer quote from this same item may cover more terms.
                let reason = if retry_terms & bit != 0 {
                    UnshownReason::Budget
                } else {
                    UnshownReason::OtherEvidence
                };
                (reason, &examples[index])
            } else {
                // The count is positive and all ordinary and sampled groups have
                // been ruled out, so a matching unselected alert must remain.
                let i = (0..items.len()).find(matches).unwrap();
                (UnshownReason::AttentionLimit, &items[i])
            };
        gaps.push(UnshownTerm {
            position: term.position,
            reason,
            item_id: row.inbox.as_ref().unwrap().item_id.clone(),
        });
    }
    gaps
}

#[derive(Default)]
struct TermPlan {
    picks: Vec<(usize, usize)>,
    covered: u64,
    required: usize,
}

// Use the real rendering costs, without consuming any candidates. The last
// accepted row's total is sufficient to replay the same choices: earlier
// skipped rows were too long even for this larger budget.
fn plan_terms(
    report: &mut DecisionReport,
    items: &mut [StatusItem],
    ordinary: &[usize],
    mut body: usize,
    budget: usize,
) -> TermPlan {
    let mut plan = TermPlan::default();
    for item in report.items.as_ref().unwrap() {
        plan.covered |= quoted_terms(&report.events[item.evidence[0]]);
    }
    if body + est_tokens(&report.status_intro()) + est_tokens(&report.page_notice()) >= budget {
        return plan;
    }
    let mut targets: Vec<_> = report
        .coverage
        .as_ref()
        .unwrap()
        .term_counts
        .iter()
        .filter(|c| c.items != 0 && plan.covered & (1u64 << (c.position - 1)) == 0)
        .map(|c| (c.items, c.position))
        .collect();
    targets.sort_unstable();
    for (_, pos) in targets {
        let bit = 1u64 << (pos - 1);
        if plan.covered & bit != 0 {
            continue;
        }
        let mut choices = Vec::new();
        for &i in ordinary {
            // Sampling moves the inbox data out of a selected item.
            if items[i].inbox.is_none() || plan.picks.iter().any(|&(j, _)| j == i) {
                continue;
            }
            for &at in items[i].evidence.iter().rev() {
                let extra = quoted_terms(&report.events[at]) & !plan.covered;
                if extra & bit != 0 {
                    choices.push((i, at, extra));
                }
            }
        }
        if choices.is_empty() {
            continue;
        }
        // Break ties by inbox order, then newest matching evidence.
        choices.sort_by_key(|&(_, _, extra)| std::cmp::Reverse(extra.count_ones()));
        let summary = report.summary.as_mut().unwrap();
        let increase = plan.picks.len() + 1;
        summary.shown_items += increase;
        summary.omitted_items -= increase;
        let header = est_tokens(&report.status_intro()) + est_tokens(&report.page_notice());
        let summary = report.summary.as_mut().unwrap();
        summary.shown_items -= increase;
        summary.omitted_items += increase;
        for (i, at, extra) in choices {
            let sample = sample_at(&mut items[i], &report.events, at);
            let cost = est_tokens(&report.item_text(&sample));
            // Reuse the group's history for alternate quotes and the final row.
            items[i].inbox = sample.inbox;
            items[i].evidence_stats = sample.evidence_stats;
            if header + body + cost <= budget {
                body += cost;
                plan.required = header + body;
                plan.covered |= extra;
                plan.picks.push((i, at));
                break;
            }
        }
    }
    plan
}
