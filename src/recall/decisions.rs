//! A read-only view of one topic. Every row quotes one archived message;
//! a later report never overwrites an earlier instruction or proves execution.
use super::{context::message, enforce_token_budget, DecisionRange, IndexSnapshot, SearchOptions};
use crate::builder::KbReadLock;
use crate::config::Config;
use crate::db::{Database, SourceRecordRow, StoredSession};
use crate::extract::{self, est_tokens};
use crate::model::{Phase, Role, Turn};
use crate::redact::Redactor;
use crate::tokenizer::QueryConcept;
use anyhow::{ensure, Result};
use chrono::{DateTime, Local, NaiveDate, TimeZone};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

mod inbox;
mod pages;
mod reflect;
pub use inbox::{
    filtered_inbox_page, inbox_defaults, inbox_page, project_inbox, update_checkpoint,
    update_inbox, update_inbox_in_scope, ChangeReason, CheckpointReceipt, EmptyReason,
    EvidenceStats, InboxChange, InboxCoverage, InboxEmpty, InboxExcerpt, InboxFilter, InboxId,
    InboxMatch, InboxQuery, InboxSummary, InboxUpdate, InboxView, ItemDetail, SnoozeUntil,
    TermCount, TermDiagnosis, TermReason, UnshownReason, UnshownTerm,
};
pub(crate) use inbox::{
    prepare_inbox_spans, refresh_inbox_spans, validate_checkpoints, validate_marks,
};
pub(super) use reflect::reflect;
mod status;
use pages::PageRequest;
pub use pages::{DecisionCursor, DecisionPage};
pub use status::{DecisionStatus, StatusItem};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Request,
    Decision,
    UserUpdate,
    Implementation,
    Verification,
    Pending,
    Artifact,
}

impl std::str::FromStr for Kind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(s))
            .map_err(|_| anyhow::anyhow!("invalid kind, expected request, decision, user_update, implementation, verification, pending or artifact"))
    }
}

impl Kind {
    pub const ALL: [Self; 7] = [
        Self::Request,
        Self::Decision,
        Self::UserUpdate,
        Self::Implementation,
        Self::Verification,
        Self::Pending,
        Self::Artifact,
    ];

    fn flag(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Decision => "decision",
            Self::UserUpdate => "user_update",
            Self::Implementation => "implementation",
            Self::Verification => "verification",
            Self::Pending => "pending",
            Self::Artifact => "artifact",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Request => "用户请求",
            Self::Decision => "历史决定",
            Self::UserUpdate => "用户修正",
            Self::Implementation => "实施记录",
            Self::Verification => "验证记录",
            Self::Pending => "待核实",
            Self::Artifact => "产物线索",
        }
    }
}

#[derive(Serialize)]
pub struct Event {
    pub kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_checkpoint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_match: Option<InboxMatch>,
    // Temporary evidence for a failed conjunction. Never serialize word bits.
    #[serde(skip)]
    partial_terms: u64,
    // The display ID can be redacted and need not identify a unique record.
    #[serde(skip)]
    source_id: String,
    pub session_id: String,
    pub cwd: String,
    pub ordered: bool,
    pub origin: Turn,
    pub location: String,
    pub reference: String,
    pub text: String,
    pub clipped: bool,
}

impl Event {
    fn heading(&self) -> String {
        format!("\n## {}\n", self.session_id)
    }

    fn local_time(&self) -> Option<DateTime<Local>> {
        self.origin
            .ts
            .and_then(|ts| Local.timestamp_opt(ts as i64, 0).single())
    }

    fn line(&self) -> String {
        let time = match self.local_time() {
            Some(date) => date.format("%Y-%m-%d %H:%M:%S").to_string(),
            None if self.ordered => "时间未知".to_owned(),
            None => "时间和顺序未知".to_owned(),
        };
        let mut line = format!(
            "- {time} · {}{}{} [{}] {}{}\n",
            if self.query_match.is_some() {
                "命中 "
            } else {
                ""
            },
            if self.since_checkpoint == Some(true) {
                "新增 "
            } else {
                ""
            },
            self.kind.label(),
            self.reference,
            self.text,
            if self.clipped { "…" } else { "" }
        );
        if let Some(hit) = &self.query_match {
            for (text, reference) in hit.excerpts() {
                if reference != self.reference || !self.text.starts_with(text) {
                    line.push_str(&format!("  命中片段 [{reference}] {text}\n"));
                }
            }
        }
        line
    }
}

#[derive(Serialize, Default)]
pub struct DecisionReport {
    // A diagnostic, never part of pages or cursor checksums.
    #[serde(skip)]
    pub timings_us: inbox::InboxTimings,
    #[serde(skip)]
    inbox_query: Option<InboxQuery>,
    #[serde(flatten)]
    snapshot: IndexSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<NaiveDate>,
    // A selected session may have no visible event after filters and budgeting.
    // Keep its identity available to the evaluator, never to the JSON renderer.
    #[serde(skip)]
    candidates: Vec<String>,
    pub events: Vec<Event>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<StatusItem>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<InboxCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<InboxSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<ItemDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overview: Option<DecisionOverview>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<DecisionPage>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_tokens: Option<usize>,
    #[serde(skip)]
    pub pages: usize,
    uncertain_order: bool,
}

const NOTICE: &str = "历史消息摘录，未核对当前状态。分类仅供回查。\n";
const MAX_CLI_TOKENS: usize = 12_000;
const MAX_MCP_TOKENS: usize = 6_000;
const PARTIAL: &str = "部分证据未显示。\n";
const UNCERTAIN: &str = "同一时刻的不同会话无法判定先后。缺时间的记录单列在末尾。\n";

/// Counts for the complete candidate scope, with no timeline excerpts.
#[derive(Serialize)]
pub struct DecisionOverview {
    pub total_evidence: usize,
    pub total_by_kind: BTreeMap<Kind, usize>,
    #[serde(flatten)]
    pub days: Option<DecisionDays>,
    pub source_partial: bool,
    /// Budget for the full text, including instructions for reading the evidence.
    pub full_tokens: usize,
}

#[derive(Serialize)]
pub struct DayCount {
    pub date: NaiveDate,
    pub count: usize,
}

#[derive(Serialize)]
pub struct DecisionDays {
    pub by_day: Vec<DayCount>,
    pub undated: usize,
}

impl DecisionDays {
    // Count the very same events as the timeline. Re-running the search for
    // each date would change the candidate sessions as well as the cost.
    fn count(events: &[Event]) -> Self {
        let mut counts = BTreeMap::new();
        let mut undated = 0;
        for event in events {
            if let Some(time) = event.local_time() {
                *counts.entry(time.date_naive()).or_default() += 1;
            } else {
                undated += 1;
            }
        }
        let by_day = counts
            .into_iter()
            .rev()
            .map(|(date, count)| DayCount { date, count })
            .collect();
        Self { by_day, undated }
    }
}

impl DecisionOverview {
    fn text(&self, report: &DecisionReport, compact: bool) -> String {
        let mut text = report.scope_notice();
        if self.source_partial {
            text.push_str("来源不完整。\n");
        }
        if let Some(days) = &self.days {
            let title = if compact {
                "本地日期 · 候选内历史记录"
            } else {
                "按日概览 · 按本地日期从新到旧排列，当前候选会话内的历史记录"
            };
            text.push_str(&format!(
                "{title}共 {} 条，现状未核实。\n",
                self.total_evidence
            ));
            for row in &days.by_day {
                text.push_str(&format!("{}  {} 条\n", row.date, row.count));
            }
            if days.undated > 0 {
                text.push_str(&format!("时间未知  {} 条\n", days.undated));
            }
            text.push_str("指定日期会重选候选会话，条数可能变化。\n");
            if !compact {
                text.push_str("未列出的日期也可能有记录。回查时去掉 --overview 和 --by-day，用 --since 当天 --before 次日。\n");
            }
            return text;
        }
        if compact {
            let single_day = report.single_day();
            if !single_day {
                text.push_str("分类概览 · ");
            }
            text.push_str(&format!(
                "历史记录共 {} 条，现状未核实。\n{}。\n",
                self.total_evidence,
                pages::kind_counts_text(&self.total_by_kind)
            ));
            if self.total_evidence > 0 {
                text.push_str(if single_day {
                    "原范围用 --kind 回查。\n"
                } else {
                    "去掉概览，保留原范围，用 --kind 查原文。\n"
                });
            }
            return text;
        }
        text.push_str(&format!(
            "分类概览 · 当前范围提取到 {} 条历史记录，未核实当前状态。\n",
            self.total_evidence
        ));
        for (&kind, &n) in &self.total_by_kind {
            text.push_str(&format!("{} {n}", kind.label()));
            if n > 0 {
                text.push_str(&format!("  --kind {}", kind.flag()));
            }
            text.push('\n');
        }
        if self.total_evidence > 0 {
            text.push_str("查看原文时去掉概览选项，保留原查询和范围。可重复使用 --kind，MCP 用 kind 或 kinds。\n");
        }
        text
    }
}

impl DecisionReport {
    fn single_day(&self) -> bool {
        // Adjacent local dates need not be exactly 24 hours apart. A relative
        // lower bound such as 24h must never be labelled a calendar day.
        self.since
            .as_ref()
            .zip(self.before)
            .is_some_and(|(start, end)| end.pred_opt().is_some_and(|day| day.to_string() == *start))
    }

    fn scope_notice(&self) -> String {
        let mut text = self.snapshot.notice();
        if let Some(start) = &self.since {
            if self.single_day() {
                text.push_str(&format!("本地 {start} 当天。\n"));
                return text;
            }
            let start = if start.ends_with(|c: char| c.is_ascii_alphabetic()) {
                format!("查询时往前 {start}")
            } else {
                format!("本地 {start}")
            };
            if let Some(end) = self.before {
                text.push_str(&format!("从{start}（含）至本地 {end}（不含）。\n"));
            } else {
                text.push_str(&format!("从{start}起（含）。\n"));
            }
        } else if let Some(day) = self.before {
            text.push_str(&format!("仅查 {day} 本地零点前的记录。\n"));
        }
        text
    }

    fn new(cfg: &Config, root: &Path) -> Result<Self> {
        Ok(Self {
            snapshot: IndexSnapshot::read(cfg, root)?,
            ..Self::default()
        })
    }

    // Count only the events retained on this page, never all candidates.
    pub(super) fn source_ids(&self) -> impl Iterator<Item = &str> {
        self.events.iter().map(|event| event.source_id.as_str())
    }

    pub fn selected(&self, id: &str) -> bool {
        self.candidates.iter().any(|candidate| candidate == id)
    }

    /// Reopen each source once. A valid reference must match the original
    /// turn and the exact quote, even if the same words occur elsewhere.
    pub fn verified_references(&self, db: &Database) -> Result<usize> {
        let mut sources = std::collections::BTreeMap::new();
        for e in &self.events {
            sources.entry(&e.source_id).or_insert_with(Vec::new).push(e);
        }
        let mut verified = 0;
        for (id, events) in sources {
            let Some(rec) = db.load_winning_source_record(id)? else {
                continue;
            };
            verified += events
                .iter()
                .filter(|e| {
                    let valid = |text: &str, reference: &str| {
                        reference
                            .parse::<super::Reference>()
                            .is_ok_and(|at| at.verifies(&rec, e.origin, text))
                    };
                    valid(&e.text, &e.reference)
                        && e.query_match.as_ref().is_none_or(|hit| {
                            hit.excerpts()
                                .all(|(text, reference)| valid(text, reference))
                        })
                })
                .count();
        }
        Ok(verified)
    }

    pub fn render(&self, budget: usize) -> String {
        if let Some(overview) = &self.overview {
            let text = overview.text(self, budget < overview.full_tokens);
            let need = est_tokens(&text);
            if need <= budget {
                return text;
            }
            // A partial list would look like a complete set of categories or days.
            let mut hint = if overview.days.is_some() {
                format!(
                    "按日概览至少需要 {need} Token，请增加预算、缩小日期范围或查看 CLI JSON。\n"
                )
            } else {
                format!("分类概览至少需要 {need} Token，请增加预算后重试。\n")
            };
            if overview.source_partial {
                hint.push_str("来源不完整。\n");
            }
            hint.push_str(&self.scope_notice());
            return enforce_token_budget(&hint, budget);
        }
        if let Some(items) = &self.items {
            return self.render_status(items, budget);
        }
        let mut body = self.scope_notice();
        if self
            .page
            .as_ref()
            .is_some_and(|p| p.available_by_kind.is_some())
        {
            body.push_str(&self.page_notice());
        } else if self.events.is_empty() && !self.truncated {
            body.push_str("当前项目和筛选条件下未找到可追溯的相关消息。\n");
        } else {
            // Keep the original layout allowance so a shorter continuation
            // notice can fund hints without moving the page boundary.
            body.push_str(if self.next_cursor.is_some() {
                "历史摘录供参考，现状未核实。\n"
            } else {
                NOTICE
            });
            body.push_str(&self.page_notice());
            if self.uncertain_order {
                body.push_str(UNCERTAIN);
            }
            for group in self.groups() {
                body.push_str(&group[0].heading());
                for event in group {
                    body.push_str(&event.line());
                }
            }
        }
        self.finish_render(body, budget)
    }

    fn finish_render(&self, mut body: String, budget: usize) -> String {
        if let Some(page) = &self.page {
            page.append_hint(&mut body, budget, self.min_tokens);
        }
        enforce_token_budget(&body, budget)
    }

    fn groups(&self) -> impl Iterator<Item = &[Event]> {
        // Group adjacent rows only. Interleaved sessions must stay chronological.
        self.events.chunk_by(|a, b| a.source_id == b.source_id)
    }

    fn kind_totals(&self, selected: impl IntoIterator<Item = Kind>) -> BTreeMap<Kind, usize> {
        let mut counts = pages::count_kinds(self.events.iter().map(|event| event.kind));
        for kind in selected {
            counts.entry(kind).or_default();
        }
        counts
    }

    fn order(&mut self) {
        // Stable order retains the actual source order for simultaneous turns.
        self.events.sort_by(|a, b| {
            a.origin
                .ts
                .unwrap_or(f64::INFINITY)
                .total_cmp(&b.origin.ts.unwrap_or(f64::INFINITY))
                .then_with(|| a.source_id.cmp(&b.source_id))
        });
        self.check_order();
    }

    fn check_order(&mut self) {
        self.uncertain_order = self.events.last().is_some_and(|e| e.origin.ts.is_none())
            || self
                .events
                .windows(2)
                .any(|w| w[0].origin.ts == w[1].origin.ts && w[0].source_id != w[1].source_id);
    }
}

pub(super) static UNRESOLVED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?ix)
        (?:尚不|未能|没有|未|没|无法|没能)(?:全部|完全)?(?:通过|跑|验证|执行|编译|测试|构建|确认|提交|完成|合并) |
        (?:测试|构建|验证|编译|验收|回归|用例|检查).{0,10}(?:失败|没过|不通过|不成功|未成功|没有成功) |
        \b(?:failed|failing|not\s+(?:yet\s+)?(?:passed|passing|implemented|committed|completed|all\s+tests)|
            did(?:n't|\s+not)\s+pass|could\s+not\s+verify|wasn't\s+verified)\b").unwrap()
});
// The boolean check can consume neighbors since the English alternatives
// start and end with word characters. Snippet offsets still use VERIFIED.
const VERIFIED_CN: &str = r"(?:测试|回归|验证|检查|验收|编译|构建|用例|单测).{0,16}(?:通过|成功|已完成)|(?:已通过|通过了).{0,12}(?:验证|测试|回归|检查|验收)";
const VERIFIED_EN: &str = r"(?:(?:tests?|build|checks?|verification|regressions?)\s+(?:(?:all|have|has|were)\s+)*(?:passed|succeeded|green)|\d+\s+passed|verified that)";
pub(super) static VERIFIED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i){VERIFIED_CN}|\b{VERIFIED_EN}\b")).unwrap());
static HAS_VERIFIED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i){VERIFIED_CN}|(?:^|\W){VERIFIED_EN}(?:$|\W)")).unwrap()
});
static TENTATIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)建议|计划|打算|是否|如果|可能|考虑|暂定|拟采用|尚未决定|没决定|可以采用|待决定|准备|要不要|(?:^|\W)(?:could|propose|suggest|should|would|might|recommend|plan to|if)(?:$|\W)").unwrap()
});
static IMPLEMENTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)已(?:经)?(?:修改|添加|新增|移除|写入|安装|改动|落地)|修复了|\b(?:committed|shipped|released|fixed|updated|added)\b").unwrap()
});

// A zero failure count in a test summary is not an unresolved issue.
static ZERO_FAILURES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?-u:\b0)\s*(?:failed\b|(?:项|个)?失败)|无失败").unwrap());

pub(super) fn classify(role: Role, s: &str) -> Option<Kind> {
    let question = s.ends_with(['?', '？', '吗', '呢']) || TENTATIVE.is_match(s);
    let failed = || UNRESOLVED.is_match(&ZERO_FAILURES.replace_all(s, ""));
    if role == Role::Prompt {
        static CHOICE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
            r"(?i)(?:我|我们|已经|最终)决定|确定采用|就用这个|\b(?:i|we) (?:have )?(?:decided|chose)\b").unwrap()
        });
        return Some(
            if !question && (extract::HAS_CHANGE.is_match(s) || s.contains("改回")) {
                Kind::UserUpdate
            } else if !question && CHOICE.is_match(s) {
                Kind::Decision
            } else if !question && failed() {
                Kind::Pending
            } else {
                Kind::Request
            },
        );
    }
    if s.ends_with(['?', '？'])
        || extract::OFFER_CN_RE.is_match(s)
        || extract::OFFER_EN_RE.is_match(s)
    {
        return None;
    }
    if extract::PENDING.is_match(s) || failed() || extract::NEG_FIX_RE.is_match(s) {
        return Some(Kind::Pending);
    }
    if question {
        return None;
    }
    if HAS_VERIFIED.is_match(s) {
        return Some(Kind::Verification);
    }
    if extract::DONE.is_match(s) || IMPLEMENTED.is_match(s) {
        return Some(Kind::Implementation);
    }
    if extract::classify_conclusion(s) == Some("decision") {
        return Some(Kind::Decision);
    }
    if extract::COMMIT_RE.is_match(s)
        || extract::REL_CODE_PATH_RE.is_match(s)
        || extract::QUOTED_PATH_RE.is_match(s)
        || extract::VER_WITH_CONTEXT.is_match(s)
    {
        return Some(Kind::Artifact);
    }
    None
}

// The user may report a completed change, then ask about its effect.
// Only the explicit first-person assertion is evidence of a change.
fn change_before_question(s: &str) -> Option<&str> {
    if !s.ends_with(['?', '？', '吗', '呢']) {
        return None;
    }
    let (claim, question) = s.split_once(['，', ','])?;
    static CHANGED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^我(?:们)?(?:刚刚|刚才|刚|已经|已)\s*(?:把|将)?.{1,100}?(?:换成|改成|改为|改回|改用|更改为).{1,100}$").unwrap()
    });
    static DOUBT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"是不是|要不要|有没有|能不能|尚未|并未|没(?:有)?(?:把|将|改|换)|没能|不想|不打算|不确定|(?:吗|吧|呢|么)$").unwrap()
    });
    let claim = claim.trim_end();
    (CHANGED.is_match(claim)
        && !TENTATIVE.is_match(claim)
        && !DOUBT.is_match(claim)
        && !question.trim_matches(['?', '？', ' ']).is_empty())
    .then_some(claim)
}

// Separate a commit, a successful check and an outstanding check even when
// they share a sentence. Never detach a conditional or question from its verb.
fn statements(role: Role, s: &str, mut emit: impl FnMut(Kind, usize, &str)) {
    if role == Role::Prompt {
        if let Some(claim) = change_before_question(s) {
            emit(Kind::UserUpdate, 0, claim);
            return;
        }
    }
    let Some(whole) = classify(role, s) else {
        return;
    };
    if role == Role::Assistant && s.contains(['，', ',', ';']) && !TENTATIVE.is_match(s) {
        let mut offset = 0;
        let mut parts = Vec::new();
        for raw in s.split_inclusive(['，', ',', ';']) {
            offset += raw.len();
            // With no earlier match a final clause cannot yield two hits.
            if offset == s.len() && parts.is_empty() {
                break;
            }
            let part = raw.trim_start();
            let start = offset - part.len();
            let part = part.trim_end_matches(['，', ',', ';']).trim_end();
            if let Some(
                kind @ (Kind::Implementation | Kind::Verification | Kind::Pending | Kind::Decision),
            ) = classify(role, part)
            {
                parts.push((kind, start, part));
            }
        }
        if parts.len() > 1 {
            for (kind, start, part) in parts {
                emit(kind, start, part);
            }
            return;
        }
    }
    emit(whole, 0, s);
}

struct Topic {
    raw: String,
    groups: Vec<QueryConcept>,
}

impl Topic {
    fn matches(&self, s: &str) -> bool {
        relevant(&self.groups, &self.raw, s)
    }
}

pub(super) fn relevant(groups: &[QueryConcept], raw: &str, s: &str) -> bool {
    let folded = s.to_lowercase();
    let mut matched = 0;
    for group in groups {
        if group.matches(&folded) {
            matched += 1;
        } else if group.exact_symbol {
            return false;
        }
    }
    folded.contains(raw) || matched >= groups.len().clamp(1, 2)
}

// A correction or an explicit outstanding check matters more than many
// keyword mentions. Ties retain the original search order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Priority {
    Mention,
    Tail,
    Decision,
    Report,
    Check,
    Pending,
    Correction,
}

pub(super) fn priority(
    session: &StoredSession,
    groups: &[QueryConcept],
    raw: &str,
    range: DecisionRange,
) -> Priority {
    use Priority::*;
    let mut best = Mention;
    for c in &session.conclusions {
        if c.origin.is_some_and(|t| t.phase == Phase::Commentary)
            || !range.contains(c.origin.and_then(|t| t.ts))
            || !relevant(groups, raw, &c.text)
        {
            continue;
        }
        best = best.max(match c.kind.as_str() {
            "user_update" => return Correction,
            "pending" => Pending,
            "decision" | "earlier_decision" => Decision,
            "reported_done" | "fix" if HAS_VERIFIED.is_match(&c.text) => Check,
            "reported_done" | "fix" => Report,
            _ => Mention,
        });
    }
    // Tail snippets do not carry timestamps. Only use them as ranking hints
    // for undated queries. Evidence still comes from the original turns.
    if range.since.is_none() && range.before.is_none() && best == Mention {
        for text in &session.asst_tail {
            if !relevant(groups, raw, text) {
                continue;
            }
            sentences(text, |_, part| {
                if best == Mention
                    && relevant(groups, raw, part)
                    && matches!(
                        classify(Role::Assistant, part),
                        Some(
                            Kind::Verification
                                | Kind::Pending
                                | Kind::Implementation
                                | Kind::Decision
                        )
                    )
                {
                    best = Tail;
                }
            });
            if best == Tail {
                break;
            }
        }
    }
    best
}

// Keep byte slices, including their punctuation, so the location always points
// back to the quotation in the original redacted role array.
pub(super) fn sentences<'a>(text: &'a str, mut visit: impl FnMut(usize, &'a str)) {
    let mut fence = None;
    let mut offset = 0;
    let mut previous = "";
    let mut parts: Vec<(usize, usize)> = Vec::new();
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let trimmed = line.trim_start();
        if trimmed.starts_with("~~~") || trimmed.starts_with("```") {
            let marker = &trimmed[..3];
            if fence == Some(marker) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(marker);
            }
            continue;
        }
        if fence.is_some()
            || trimmed.starts_with('>')
            || line.starts_with("    ")
            || line.starts_with('\t')
        {
            continue;
        }
        // Repeated log lines have identical sentence boundaries. Always
        // emit slices of the current line so references retain their origin.
        if previous == line {
            for &(i, len) in &parts {
                visit(start + i, &line[i..i + len]);
            }
            continue;
        }
        // Stream long lines without retaining their sentence boundaries.
        previous = if line.len() <= 512 { line } else { "" };
        parts.clear();
        for (i, part) in extract::sentences(line, false) {
            if !previous.is_empty() {
                parts.push((i, part.len()));
            }
            visit(start + i, part);
        }
    }
}

// None is not a self-contained change. An empty subject means "change it".
fn correction_subject(text: &str) -> Option<&str> {
    static CORRECTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)^(?:不对[，,\s]*|更正[，,\s]*|还是|那就|请|把它|把这个|actually[,\s]*)*
            ([\p{Han}]{2,12}|[把将]?\s*[a-z_][a-z0-9_-]*)??\s*(?:改成|改为|改回|换成|改用|默认|change\s+(?:it\s+|this\s+)?to\s+)
            \s*(?:默认)?(?:打开|关闭|启用|禁用|开启|on|off|true|false|enabled|disabled|[0-9]+\s*(?:ms|s|秒|毫秒)?)[吧。.!！]?$").unwrap()
    });
    let captures = CORRECTION.captures(text.trim())?;
    let name = captures.get(1).map_or("", |name| name.as_str());
    Some(
        name.rsplit('的')
            .next()?
            .trim_start_matches(['把', '将'])
            .trim(),
    )
}

pub(super) fn contains_identifier(text: &str, name: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
        .any(|word| word.eq_ignore_ascii_case(name))
}

// Require a complete list, not a substring of /work/demo, ./src/config,
// a URL or a filename. Keep the names separate from the component prefix.
fn slash_identifiers(text: &str) -> Option<&str> {
    static LIST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?x)(?:^|[\s\p{Han}（(,，:：])
            ([a-zA-Z_][a-zA-Z0-9_-]*(?:(?:/|[\x20\t]+/[\x20\t]+)[a-zA-Z_][a-zA-Z0-9_-]*)+)
            (?:$|[\s\p{Han}）),，。!！?？;；:：]|\.(?:\s|$))",
        )
        .unwrap()
    });
    if !text.contains('/') {
        return None;
    }
    LIST.captures_iter(text).find_map(|caps| {
        let names = caps.get(1)?;
        // "timeout in src/config" names one setting and its location.
        let prefix = text[..names.start()].trim_end();
        let location = prefix.split_whitespace().next_back().is_some_and(|word| {
            ["in", "under", "from", "at"]
                .iter()
                .any(|p| word.eq_ignore_ascii_case(p))
        });
        (!location).then_some(names.as_str())
    })
}

fn shares_subject(subject: &str, previous: &str) -> bool {
    if subject.is_ascii() {
        return subject.is_empty() || contains_identifier(previous, subject);
    }
    subject
        .char_indices()
        .skip(1)
        .zip(subject.char_indices())
        .any(|((end, ch), (start, _))| previous.contains(&subject[start..end + ch.len_utf8()]))
}

fn short_correction(text: &str, previous: &str, topic: &str) -> bool {
    correction_subject(text).is_some_and(|subject| {
        shares_subject(subject, previous) && applies_to_field(subject, topic, previous)
    })
}

pub(super) struct Correction<'a> {
    pub request: usize,
    field: &'a str,
}

impl Correction<'_> {
    // A component name alone can retrieve the change. A question naming
    // one of its fields must not inherit a change to a sibling field.
    pub fn applies(&self, topic: &str, request: &str) -> bool {
        applies_to_field(self.field, topic, request)
    }
}

pub(super) fn field_topic(topic: &str) -> &str {
    topic.trim().trim_end_matches(['?', '？', '。']).trim_end()
}

fn applies_to_field(subject: &str, topic: &str, request: &str) -> bool {
    let topic = field_topic(topic);
    // Slashes in a leading project path are not a list of settings.
    let (owner, fields) = request.split_once('的').unwrap_or(("", request));
    let identifiers = slash_identifiers(fields);
    let multiple = identifiers.is_some()
        || request.contains(['和', '与', '、', '及'])
        || request.contains("还有")
        || fields.contains('／')
        || fields.split_once('/').is_some_and(|(left, right)| {
            left.trim_end().ends_with(crate::tokenizer::is_cjk)
                || right.trim_start().starts_with(crate::tokenizer::is_cjk)
        });
    if multiple && subject.is_empty() {
        return false;
    }
    // A query may omit 的 or name just the field. Keep a component-only
    // lookup broad, but never treat a partial field as the component.
    let field = topic.rsplit_once('的').map_or_else(
        || {
            let last = topic.split_whitespace().next_back().unwrap_or("");
            // With no list or 的, a standalone name in the request may be
            // the component. A fragment of a longer identifier never is.
            let component = identifiers
                .and_then(|names| request.split_once(names))
                .map_or(
                    if owner.is_empty() { request } else { owner },
                    |(prefix, _)| prefix,
                );
            if last.is_ascii() && !contains_identifier(component, last) {
                return last;
            }
            topic
                .rsplit(|c| !crate::tokenizer::is_cjk(c))
                .next()
                .unwrap_or("")
        },
        |(_, field)| field.trim(),
    );
    // The query is folded, but the correction and request retain their spelling.
    // Compare complete identifiers so timeout does not inherit timeout_ms.
    if !field.is_empty()
        && field
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return if subject.is_empty() {
            contains_identifier(fields, field)
        } else {
            subject.eq_ignore_ascii_case(field)
        };
    }
    if field.chars().count() < 2 || (field == topic && owner.trim_end().ends_with(field)) {
        return true;
    }
    if subject.is_empty() {
        return request.contains(field);
    }
    subject == field || (!multiple && (subject.contains(field) || field.contains(subject)))
}

// Follow adjacent user changes through acknowledgements. Each ordinary
// prompt starts a new exchange, even if a previous request used the same name.
pub(super) fn corrections(rec: &SourceRecordRow) -> BTreeMap<usize, Correction<'_>> {
    let mut links = BTreeMap::new();
    let mut root: Option<(usize, &str)> = None;
    let mut field = "";
    for turn in rec.timeline.iter().filter(|t| t.role == Role::Prompt) {
        let Some(text) = rec.prompts.get(turn.index) else {
            root = None;
            continue;
        };
        if let Some(((index, prior), name)) = root.zip(correction_subject(text)) {
            if shares_subject(name, prior) {
                if !name.is_empty() {
                    field = name;
                }
                links.insert(
                    turn.index,
                    Correction {
                        request: index,
                        field,
                    },
                );
                continue;
            }
        }
        root = Some((turn.index, text));
        field = "";
    }
    links
}

// An explicitly labelled new task ends inherited relevance. Ordinary
// headings such as "验证结果" under the current task remain eligible.
pub(super) fn new_task(s: &str) -> bool {
    static TASK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"^(?:#{1,6}\s+|\*\*|[-*]\s+)?(?:另一个(?:项目|任务)|切换到|另外一项|其他任务|(?:项目|任务)\s*[:：])|^(?:#{1,6}\s+|\*\*)(?:[A-Z][a-z]+[A-Z][a-zA-Z0-9_]+|[a-zA-Z0-9]+[-_][a-zA-Z0-9_-]+)").unwrap()
    });
    TASK.is_match(s)
}

// A comma can separate two named components as well as two checks on
// one component. Only the latter can inherit the preceding topic.
fn named_component(s: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:而|但|另外|同时|以及|and\s+|but\s+)?[\s*\x60]*(?:[A-Z][a-z]+[A-Z]|[A-Za-z][A-Za-z0-9]+[-_][A-Za-z])").unwrap()
    });
    NAME.is_match(s) || new_task(s)
}

// A long sentence can put the actual correction or verification at the
// end. Do not cite just the introduction with a label it cannot support.
fn quote_start(kind: Kind, s: &str) -> usize {
    if extract::budget_prefix(s, 140).len() == s.len() {
        return 0;
    }
    let cue = match kind {
        Kind::UserUpdate => extract::USER_CHANGE.find(s),
        Kind::Verification => VERIFIED.find(s),
        Kind::Pending => extract::PENDING.find(s).or_else(|| UNRESOLVED.find(s)),
        Kind::Implementation => extract::COMMIT_RE
            .find(s)
            .or_else(|| extract::DONE.find(s))
            .or_else(|| IMPLEMENTED.find(s)),
        Kind::Decision => {
            static CHOICE: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"(?i)最终决定|决定|采用|改用|改为|decided to|we chose").unwrap()
            });
            CHOICE.find(s)
        }
        _ => None,
    };
    let Some(cue) = cue else { return 0 };
    if est_tokens(&s[..cue.end()]) < 110 {
        return 0;
    }
    s[..cue.start()]
        .char_indices()
        .rev()
        .nth(36)
        .map_or(0, |(i, _)| i)
}

struct Pick {
    kind: Kind,
    start: usize,
    weight: (bool, bool),
    quote: String,
    clipped: bool,
}

// Without a timeline these are independent role arrays, never an inferred
// exchange. Such events remain unordered and cannot prove completion.
fn source_turns(rec: &SourceRecordRow) -> impl DoubleEndedIterator<Item = Turn> + '_ {
    let (prompts, replies) = if rec.timeline.is_empty() {
        (rec.prompts.len(), rec.asst.len())
    } else {
        (0, 0)
    };
    rec.timeline
        .iter()
        .copied()
        .chain((0..prompts).map(|i| Turn::prompt(i, None)))
        .chain((0..replies).map(|i| Turn::assistant(i, None)))
}

fn source_text<'a>(
    rec: &'a SourceRecordRow,
    turn: &mut Turn,
    range: DecisionRange,
) -> Option<&'a str> {
    if turn.phase == Phase::Commentary {
        return None;
    }
    let text = message(rec, *turn)?;
    if text.starts_with("[external_agent_tool_") {
        return None;
    }
    turn.ts = turn.ts.filter(|&ts| {
        ts.is_finite() && ts > 0. && Local.timestamp_opt(ts as i64, 0).single().is_some()
    });
    if !range.contains(turn.ts) {
        return None;
    }
    Some(text)
}

// Full-text matches cover a whole session. For a session crossing a bound,
// require a matching turn inside the window before it can take a ranking slot.
pub(super) fn outside_window(
    db: &Database,
    ids: impl Iterator<Item = i64>,
    range: DecisionRange,
    groups: &[QueryConcept],
    raw: &str,
) -> Result<std::collections::HashSet<i64>> {
    let mut excluded = std::collections::HashSet::new();
    let Some(end) = range.before else {
        return Ok(excluded);
    };
    let ids = ids.collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(excluded);
    }
    let mut stmt = db.conn.prepare_cached(
        "SELECT s.doc_id, s.canonical_id FROM json_each(?1) AS hits
         CROSS JOIN sessions s ON s.doc_id = hits.value
         WHERE s.end_ts >= ?2 OR s.start_ts < ?3",
    )?;
    let rows = stmt.query_map(
        rusqlite::params![serde_json::to_string(&ids)?, end.timestamp(), range.since],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )?;
    let crossing = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    for batch in crossing.chunks(64) {
        let keys = batch.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>();
        db.visit_winners(&keys, |i, rec| {
            if !rec.timeline.iter().copied().any(|mut turn| {
                source_text(&rec, &mut turn, range).is_some_and(|text| relevant(groups, raw, text))
            }) {
                excluded.insert(batch[i].0);
            }
        })?;
    }
    Ok(excluded)
}

impl Pick {
    fn new(kind: Kind, start: usize, s: &str, weight: (bool, bool)) -> Self {
        let skip = quote_start(kind, s);
        let safe = Redactor::redact_inplace(&s[skip..]);
        let quote = extract::budget_prefix(&safe, 140);
        Self {
            kind,
            start: start + skip,
            weight,
            quote: quote.to_owned(),
            clipped: skip > 0 || quote.len() < safe.len(),
        }
    }

    fn event(
        self,
        rec: &SourceRecordRow,
        session_id: &str,
        cwd: &str,
        turn: Turn,
        text: &str,
    ) -> Event {
        let pos = text[..self.start].chars().count();
        let location = format!("{} #{} @ char {pos}", turn.label(), turn.index);
        Event {
            kind: self.kind,
            since_checkpoint: None,
            query_match: None,
            partial_terms: 0,
            source_id: rec.canonical_id.clone(),
            session_id: session_id.to_owned(),
            cwd: cwd.to_owned(),
            ordered: !rec.timeline.is_empty(),
            origin: turn,
            reference: super::reference::seal(&rec.canonical_id, &location, text),
            location,
            text: self.quote,
            clipped: self.clipped,
        }
    }
}

impl Topic {
    fn collect(
        &self,
        rec: &SourceRecordRow,
        cwd: &str,
        range: DecisionRange,
        report: &mut DecisionReport,
        status: bool,
    ) {
        let ordered = !rec.timeline.is_empty();
        let session_id = crate::recall::reference::display_id(&rec.canonical_id);
        let mut matched_prompt = None;
        let links = corrections(rec);
        let mut matched_request = None;
        let mut linked = false;
        let mut visit = |mut turn: Turn| {
            let is_prompt = turn.role == Role::Prompt;
            let previous = if is_prompt {
                linked = false;
                matched_prompt.take()
            } else {
                None
            };
            let Some(text) = source_text(rec, &mut turn, range) else {
                if is_prompt {
                    matched_request = None;
                }
                return;
            };
            // Only propagate a request that actually matched in this window.
            // Keep its identity through changes to other fields, but do not
            // quote those changes or their acknowledgements for this field.
            let mut followup = previous.is_some() && super::artifacts::commit_followup(text);
            if is_prompt {
                if let Some(link) = links
                    .get(&turn.index)
                    .filter(|link| Some(link.request) == matched_request)
                {
                    if !link.applies(&self.raw, &rec.prompts[link.request]) {
                        return;
                    }
                    followup = true;
                } else {
                    matched_request = None;
                }
            }
            if !linked && !followup && !self.matches(text) {
                return;
            }

            let mut picks: Vec<Pick> = Vec::new();
            let mut nearby = 0usize;
            let mut inherit = linked;
            let mut prompt_subject = None;
            sentences(text, |start, s| {
                let direct = self.matches(s);
                if !direct && new_task(s) {
                    inherit = false;
                    nearby = 0;
                    prompt_subject = None;
                    if is_prompt {
                        matched_prompt = None;
                    }
                }
                let relevant = if is_prompt {
                    let correction =
                        prompt_subject.is_some_and(|prior| short_correction(s, prior, &self.raw));
                    prompt_subject = direct.then_some(&text[start..start + s.len()]);
                    if ordered && direct {
                        matched_prompt = Some(text);
                    }
                    direct || followup || correction
                } else {
                    // A short reply may omit the subject. For long reports
                    // retain local evidence near an explicit mention.
                    let in_range = direct || nearby > 0 || (inherit && start < 900);
                    nearby = if direct && ordered {
                        2
                    } else {
                        nearby.saturating_sub(1)
                    };
                    in_range
                };
                if !relevant {
                    return;
                }
                let sentence_len = s.len();
                statements(turn.role, s, |kind, offset, s| {
                    if is_prompt && s.len() < sentence_len && !self.matches(s) {
                        return;
                    }
                    if !is_prompt
                        && (s.len() < sentence_len || !direct)
                        && named_component(s)
                        && !self.matches(s)
                    {
                        return;
                    }
                    // Distinct checks can share a turn and a category. Keep
                    // straight quotations, not a synthesized per-turn summary.
                    let actionable = !matches!(kind, Kind::Request | Kind::Artifact);
                    if status {
                        if !actionable {
                            return;
                        }
                        if !direct && !is_prompt {
                            // A short answer may repeat the named check from
                            // the question, but a bare "passed" proves nothing.
                            let subject = status::subject(s);
                            if !inherit
                                || subject.chars().count() < 2
                                || !matched_prompt
                                    .is_some_and(|q| q.to_lowercase().contains(&subject))
                            {
                                return;
                            }
                        }
                        // Keep hashing work bounded for pasted logs. Never
                        // infer closure from a partial set of statements.
                        if picks.len() >= 64 {
                            report.truncated = true;
                            return;
                        }
                    }
                    let weight = (direct, extract::COMMIT_RE.is_match(s));
                    let pick = Pick::new(kind, start + offset, s, weight);
                    let same = picks.iter().enumerate().filter(|(_, p)| p.kind == kind);
                    if same.clone().any(|(_, p)| p.quote == pick.quote) {
                        return;
                    }
                    if !status {
                        let multi = actionable && direct;
                        if let Some((i, old)) = same.clone().min_by_key(|(_, p)| p.weight) {
                            if !multi || same.count() >= 4 || !old.weight.0 {
                                if old.weight > weight || (old.weight == weight && !multi) {
                                    return;
                                }
                                picks.remove(i);
                            }
                        }
                    }
                    picks.push(pick);
                });
            });
            if is_prompt {
                linked = matched_prompt.is_some() || followup;
                if matched_prompt.is_some() && matched_request.is_none() {
                    matched_request = Some(turn.index);
                }
            }
            report.events.extend(
                picks
                    .into_iter()
                    .map(|pick| pick.event(rec, &session_id, cwd, turn, text)),
            );
        };
        for turn in source_turns(rec) {
            visit(turn);
        }
    }
}

// Index summaries can omit an implementation in the middle of a session.
// Inspect only the already scoped shortlist and stop on the first direct
// report. Long transcripts cannot exhaust the budget for smaller candidates.
pub(super) fn implementation_rank<'a>(
    db: &Database,
    candidates: impl Iterator<Item = (usize, &'a StoredSession)>,
    groups: &[QueryConcept],
    raw: &str,
    range: DecisionRange,
) -> Result<Option<usize>> {
    let mut remaining = 256 * 1024;
    for (rank, candidate) in candidates {
        if candidate.raw_chars > remaining {
            continue;
        }
        remaining -= candidate.raw_chars;
        let Some(rec) = db.load_winning_source_record(&candidate.canonical_id)? else {
            continue;
        };
        for mut turn in source_turns(&rec).filter(|turn| turn.role == Role::Assistant) {
            let Some(text) = source_text(&rec, &mut turn, range) else {
                continue;
            };
            if !relevant(groups, raw, text) {
                continue;
            }
            let mut found = false;
            sentences(text, |_, sentence| {
                if !found && relevant(groups, raw, sentence) {
                    statements(turn.role, sentence, |kind, _, part| {
                        found |= kind == Kind::Implementation && relevant(groups, raw, part);
                    });
                }
            });
            if found {
                return Ok(Some(rank));
            }
        }
    }
    Ok(None)
}

// Look only at chunks in the scoped shortlist, not all transcripts containing
// a common word. FTS identifies likely turns, never the status of a check.
pub(super) fn short_check_rank(
    db: &Database,
    ids: &[i64],
    sessions: &std::collections::HashMap<i64, StoredSession>,
    raw: &str,
    range: DecisionRange,
) -> Result<Option<usize>> {
    let Some(term) = super::quote_fts_term(raw) else {
        return Ok(None);
    };
    let mut stmt = db.conn.prepare(
        "SELECT c.doc_id, c.msg_idx, c.char_end FROM sessions_fts
         JOIN session_chunks c ON c.chunk_id = -sessions_fts.rowid
         WHERE sessions_fts MATCH ?1 AND c.doc_id IN (SELECT value FROM json_each(?2))
           AND c.role = 'assistant' AND c.char_start = 0 AND c.char_end <= 256
         ORDER BY c.char_end, c.doc_id, c.msg_idx LIMIT 64",
    )?;
    let mut rows = stmt.query(rusqlite::params![term, serde_json::to_string(ids)?])?;
    let mut sources = std::collections::HashMap::new();
    let mut remaining = 1024 * 1024;
    let mut checks = std::collections::HashMap::new();
    let mut first = None;
    while let Some(row) = rows.next()? {
        let id = row.get::<_, i64>(0)?;
        let index = row.get::<_, usize>(1)?;
        let len = row.get::<_, usize>(2)?;
        let Some(session) = sessions.get(&id) else {
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = sources.entry(id) {
            if session.raw_chars > remaining {
                continue;
            }
            remaining -= session.raw_chars;
            slot.insert(db.load_winning_source_record(&session.canonical_id)?);
        }
        let Some(rec) = &sources[&id] else { continue };
        let Some(mut turn) =
            source_turns(rec).find(|t| t.role == Role::Assistant && t.index == index)
        else {
            continue;
        };
        let Some(text) = source_text(rec, &mut turn, range) else {
            continue;
        };
        if text.chars().count() != len {
            continue;
        }
        let mut found = false;
        sentences(text, |_, sentence| {
            statements(Role::Assistant, sentence, |kind, _, part| {
                found |= kind == Kind::Verification && part.to_lowercase().contains(raw);
            });
        });
        if found {
            // Two different checks carry more history than one short line
            // repeated across the thread. Keep the first as a fallback.
            if let Some(prior) = checks.insert(id, text.to_owned()) {
                if prior != text {
                    return Ok(ids.iter().position(|&doc| doc == id));
                }
            }
            first.get_or_insert(id);
        }
    }
    Ok(first.and_then(|id| ids.iter().position(|&doc| doc == id)))
}

pub fn project_decisions(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
) -> Result<DecisionReport> {
    decision_page(cfg, root, opts, budget, false, None)
}

pub fn project_status(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
) -> Result<DecisionReport> {
    decision_page(cfg, root, opts, budget, true, None)
}

// The trailing question asks for the history, not another keyword to find
// in every quote. Keep substantive qualifiers such as the device or feature.
pub(super) fn subject(query: &str) -> &str {
    static QUESTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?x)
          (?:的|\s)*(?:上次|后来|最后|目前|现在|当时|之前|还有|还有哪些|还剩|有哪些|是否|进展|状态|结果|验证|测试|改成|修改|改动|实施|实现|更新|修复|怎么样|如何|怎么|什么|哪些|决定|待验证|待办|完成|处理|做了|有没有|通过|了|的|地方|吗|呢|\s){2,}[?？]$
        ").unwrap()
    });
    let query = query.trim();
    if let Some(m) = QUESTION.find(query) {
        let topic = query[..m.start()].trim_end();
        if topic.chars().count() >= 2 {
            return topic;
        }
    }
    query
}

/// A status depends on the complete history, including later corrections and checks.
pub enum DecisionView {
    Timeline(Option<Kind>),
    /// A set has no input order or repetitions. An empty set is unfiltered.
    TimelineKinds(BTreeSet<Kind>),
    Overview,
    ByDay,
    Status,
}

impl DecisionView {
    fn unfiltered(status: bool) -> Self {
        if status {
            Self::Status
        } else {
            Self::Timeline(None)
        }
    }

    pub fn page(
        self,
        cfg: &Config,
        root: &Path,
        opts: &SearchOptions,
        budget: usize,
        cursor: Option<&DecisionCursor>,
    ) -> Result<DecisionReport> {
        let range = DecisionRange::parse(opts.since.as_deref(), None)?;
        self.page_in(cfg, root, opts, budget, cursor, range)
    }

    /// Use the same resolved time bounds for candidate ranking and evidence.
    pub fn page_in(
        self,
        cfg: &Config,
        root: &Path,
        opts: &SearchOptions,
        budget: usize,
        cursor: Option<&DecisionCursor>,
        range: DecisionRange,
    ) -> Result<DecisionReport> {
        trace(
            cfg,
            root,
            opts,
            budget,
            self,
            PageRequest::One(cursor),
            range,
        )
    }
}

pub fn decision_page(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
    status: bool,
    cursor: Option<&DecisionCursor>,
) -> Result<DecisionReport> {
    let view = DecisionView::unfiltered(status);
    view.page(cfg, root, opts, budget, cursor)
}

pub fn all_decision_pages(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
    status: bool,
) -> Result<DecisionReport> {
    let view = DecisionView::unfiltered(status);
    let range = DecisionRange::parse(opts.since.as_deref(), None)?;
    trace(cfg, root, opts, budget, view, PageRequest::All, range)
}

// Both the timeline and the brief need the same winning messages and
// correction links, before any page boundary or display budget is applied.
fn collect_report(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    range: DecisionRange,
    status: bool,
) -> Result<(DecisionReport, Topic)> {
    let page = super::search(cfg, root, opts, super::SearchMode::Decisions(range))?;
    let db = Database::open_readonly(root)?;
    let topic = Topic {
        raw: subject(&opts.query)
            .chars()
            .take(512)
            .collect::<String>()
            .to_lowercase(),
        groups: page.concepts,
    };
    let mut report = DecisionReport::new(cfg, root)?;
    if !status && range.since.is_some() {
        report.since = opts.since.as_deref().map(|s| s.trim().to_owned());
    }
    report.before = range.before.map(|end| end.date_naive());
    for hit in page.hits {
        if let Some(rec) = db.load_winning_source_record(&hit.canonical_id)? {
            report.truncated |= rec.truncated_messages != 0 || rec.unsupported_messages != 0;
            topic.collect(&rec, &hit.cwd, range, &mut report, status);
        } else {
            report.truncated = true;
        }
        report.candidates.push(hit.canonical_id);
    }
    Ok((report, topic))
}

fn trace(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
    view: DecisionView,
    pages: PageRequest<'_>,
    range: DecisionRange,
) -> Result<DecisionReport> {
    ensure!(!opts.query.trim().is_empty(), "query is required");
    ensure!(
        opts.cwd.as_deref().is_some_and(|s| !s.trim().is_empty()),
        "cwd is required"
    );
    ensure!(
        (1..=12).contains(&opts.limit),
        "limit must be between 1 and 12"
    );
    ensure!(budget > 0, "max_tokens must be positive");
    ensure!(
        !matches!(view, DecisionView::Overview | DecisionView::ByDay)
            || matches!(pages, PageRequest::One(None)),
        "overview cannot be paginated"
    );
    ensure!(
        range.before.is_none() || !matches!(view, DecisionView::Status),
        "before cannot be combined with status"
    );
    let _lock = KbReadLock::acquire(root)?;
    let status = matches!(view, DecisionView::Status);
    let (mut report, topic) = collect_report(cfg, root, opts, range, status)?;
    let mut kinds = match view {
        DecisionView::Overview | DecisionView::ByDay => {
            let mut overview = DecisionOverview {
                total_evidence: report.events.len(),
                total_by_kind: report.kind_totals(Kind::ALL),
                days: matches!(view, DecisionView::ByDay)
                    .then(|| DecisionDays::count(&report.events)),
                source_partial: report.truncated,
                full_tokens: 0,
            };
            overview.full_tokens = est_tokens(&overview.text(&report, false));
            if budget < overview.full_tokens {
                let minimum = est_tokens(&overview.text(&report, true));
                if budget < minimum {
                    report.min_tokens = Some(minimum);
                    report.truncated = true;
                }
            }
            report.events.clear();
            report.overview = Some(overview);
            return Ok(report);
        }
        DecisionView::Timeline(kind) => kind.into_iter().collect(),
        DecisionView::TimelineKinds(kinds) => kinds,
        DecisionView::Status => BTreeSet::new(),
    };
    // Preserve topic linking, corrections and per-turn selection. A filtered
    // result must be a subset of the same timeline before budgeting.
    let mut available_by_kind = None;
    if !kinds.is_empty() {
        if report.events.iter().any(|e| kinds.contains(&e.kind)) {
            report.events.retain(|event| kinds.contains(&event.kind));
        } else {
            // Use only this request's extracted timeline, never a broader search.
            available_by_kind = Some(pages::count_kinds(report.events.iter().map(|e| e.kind)));
            report.events.clear();
        }
    }
    report.order();
    if status {
        report.prepare_status(Some(&topic));
    }
    // A zero here means the selection had no such event before pagination.
    // A later page can still contain any category with a positive count.
    let total_by_kind = (kinds.len() > 1).then(|| report.kind_totals(kinds.iter().copied()));
    // Record source limitations before pagination can also set truncated.
    report.page = Some(DecisionPage {
        // A one-element selection keeps the original JSON and cursor semantics.
        kind: if kinds.len() == 1 {
            kinds.pop_first()
        } else {
            None
        },
        kinds,
        total_evidence: report.events.len(),
        total_by_kind,
        shown_evidence: 0,
        remaining_evidence: report.events.len(),
        remaining_items: report.items.as_ref().map(Vec::len),
        remaining_by_kind: None,
        available_by_kind,
        source_partial: report.truncated,
        suggested_max_tokens: None,
        next_page_tokens: None,
    });
    report.paginate(root, opts, budget, pages)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_success_or_decision_is_inferred_from_negative_or_tentative_text() {
        for s in [
            "测试没通过。",
            "回归未全部通过。",
            "3 tests failed.",
            "Tests did not pass.",
            "Build not yet verified.",
        ] {
            assert_eq!(classify(Role::Assistant, s), Some(Kind::Pending), "{s}");
        }
        for s in ["15 passed, 0 failed.", "50 项测试通过，0 个失败。"] {
            assert_eq!(
                classify(Role::Assistant, s),
                Some(Kind::Verification),
                "{s}"
            );
        }
        for s in [
            "建议采用方案 A。",
            "要不要改用方案 B？",
            "We could switch if tests passed.",
        ] {
            assert_eq!(classify(Role::Assistant, s), None, "{s}");
        }
    }

    #[test]
    fn boolean_classifiers_preserve_unicode_boundaries_and_exact_quotes() {
        let neighbors = ["", "_", "中", "K", "\u{301}", "\u{200d}", "🌐", " ", "."];
        for left in neighbors {
            for right in neighbors {
                for claim in ["TESTS passed", "checks have succeeded", "١٣ passed"] {
                    let text = format!("{left}{claim}{right}");
                    assert_eq!(
                        HAS_VERIFIED.is_match(&text),
                        VERIFIED.is_match(&text),
                        "{text}"
                    );
                }
                let version = format!("{left}v1.2.3{right}");
                assert_eq!(
                    extract::VER_WITH_CONTEXT.is_match(&version),
                    extract::VER_RE.is_match(&version),
                    "{version}"
                );
            }
        }
        assert_eq!(
            VERIFIED.find("🌐TESTS passed!").unwrap().as_str(),
            "TESTS passed"
        );
        assert_eq!(classify(Role::Assistant, "🌐might! tests passed"), None);
        assert_eq!(
            classify(Role::Assistant, "中might! tests passed"),
            Some(Kind::Verification)
        );
    }

    #[test]
    fn repeated_lines_retain_the_current_slice_and_clause_offsets() {
        let line = "  🧪，已实现，测试通过。仍需复测。\r\n";
        let text = format!("{line}{line}~~~\n{line}~~~\n{line}");
        let mut quotes = Vec::new();
        sentences(&text, |at, s| {
            assert_eq!(s.as_ptr(), text[at..].as_ptr());
            statements(Role::Assistant, s, |_, off, quote| {
                assert_eq!(quote.as_ptr(), text[at + off..].as_ptr());
                quotes.push(quote.to_owned());
            });
        });
        assert_eq!(quotes, ["已实现", "测试通过。", "仍需复测。"].repeat(3));
    }
}
