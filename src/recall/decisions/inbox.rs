//! Project handoff over a bounded window of recent exchanges.
//! Resolve status before filtering or paginating, using original statements.
use super::{
    sentences, source_text, source_turns, statements, Config, Database, DecisionCursor,
    DecisionReport, DecisionStatus, KbReadLock, Kind, PageRequest, Pick, Redactor, SearchOptions,
    SourceRecordRow,
};
use crate::bindings::Bindings;
use crate::builder::KbLockGuard;
use crate::recall::{
    check_gate_locked, recent_sessions, DecisionRange, GateCheck, SearchFilters, Workspace,
};
use anyhow::{ensure, Context, Result};
use chrono::Utc;
pub(crate) use marks::validate_marks;
use marks::Marks;
pub use marks::{InboxChange, InboxId, InboxUpdate, InboxView, SnoozeUntil};
use regex::Regex;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::LazyLock,
    time::Instant,
};

mod checkpoint;
mod history;
pub use history::{EvidenceStats, ItemDetail};
mod marks;
mod query;
mod spans;
mod summary;
pub(crate) use checkpoint::validate_checkpoints;
pub use checkpoint::{update_checkpoint, ChangeReason, CheckpointReceipt};
pub use query::{
    EmptyReason, InboxEmpty, InboxExcerpt, InboxMatch, InboxQuery, TermCount, TermDiagnosis,
    TermReason,
};
pub(crate) use spans::{prepare_inbox_spans, refresh_inbox_spans};
pub use summary::{InboxSummary, UnshownReason, UnshownTerm};

#[derive(Default, Serialize)]
pub struct InboxTimings {
    #[serde(flatten)]
    sources: crate::builder::SourceTimings,
    checkpoint_read: u128,
    session_query: u128,
    read_evidence: u128,
    mark_lookup: u128,
    total: u128,
}

const MAX_SESSIONS: usize = 64;
const MAX_MESSAGES: usize = 96;
const MAX_BYTES: usize = 128 * 1024;

pub fn inbox_defaults(deep: bool) -> (usize, usize) {
    if deep {
        (MAX_SESSIONS, 6000)
    } else {
        (24, 2000)
    }
}

#[derive(Serialize)]
pub struct InboxCoverage {
    pub view: InboxView,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_ids: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matching_evidence: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty: Option<InboxEmpty>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all_terms: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub any_term: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub term_counts: Vec<TermCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_checkpoint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_gap: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_sessions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catch_up: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_sessions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_items: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<ChangeReason>,
    #[serde(skip)]
    unchanged: HashSet<String>,
    pub marked_items: usize,
    pub hidden_items: usize,
    pub review_items: usize,
    pub cross_session_items: usize,
    pub scanned_sessions: usize,
    pub more_sessions: bool,
    pub limited_sessions: usize,
    pub recovered_items: usize,
    pub unavailable_marks: usize,
    pub total_items: usize,
    pub by_status: BTreeMap<DecisionStatus, usize>,
    pub multiple_directories: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<DecisionStatus>,
}

impl InboxCoverage {
    pub(super) fn notice(&self, summary: bool) -> String {
        let title = self.state.map_or(
            match self.view {
                InboxView::Active => "待跟进",
                InboxView::Marked => "个人标记",
                InboxView::Review => "需复查",
                InboxView::Changes => "待办变化",
                InboxView::All => "全部事项",
            },
            DecisionStatus::label,
        );
        let mut text = if let Some(extra) = self.extra_sessions {
            format!(
                "已查 {} 个会话（含补查 {extra} 个），{title}共 {} 项。",
                self.scanned_sessions, self.total_items
            )
        } else {
            format!(
                "最近 {} 个会话，{title}共 {} 项。",
                self.scanned_sessions, self.total_items
            )
        };
        if self.all_terms == Some(true) {
            text.push_str("同一条证据须包含全部关键词。");
        } else if self.any_term == Some(true) {
            text.push_str("命中任一关键词即可。");
        }
        if let Some(empty) = &self.empty {
            text.push_str(&empty.notice(self));
        } else if let Some(count) = self.matching_evidence {
            text.push_str(&format!("关键词命中 {count} 条证据，状态依据整组证据。"));
        }
        if !self.term_counts.is_empty() {
            text.push_str("按词位统计（本次展示/总计，各词可重叠）");
            for c in &self.term_counts {
                text.push_str(&format!(
                    " #{} {}/{}项 {}/{}条",
                    c.position, c.shown_items, c.items, c.shown_evidence, c.evidence
                ));
            }
            text.push('。');
        }
        if self.compact == Some(true) && self.empty.is_none() {
            text.push_str("精简清单，每项预览一条原文。用 --item 加完整 ID 展开。");
        }
        if let Some(reason) = self.reason {
            text.push_str(reason.label().trim_start_matches([' ', '·']));
            text.push('。');
        }
        if let Some(left) = self.remaining_items {
            text.push_str(&format!("本页后还剩 {left} 项。"));
        }
        if self.has_checkpoint == Some(false) {
            text.push_str("本范围尚未保存检查点，显示当前匹配的待办。");
        } else if let Some(ts) = self.checkpoint_at {
            if let Some(at) = chrono::DateTime::from_timestamp(ts, 0) {
                text.push_str(&format!(
                    "自 {} 的检查点以来。",
                    at.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S %:z")
                ));
            }
        }
        if self.by_status.len() > 1 || (summary && !self.by_status.is_empty()) {
            let counts = self
                .by_status
                .iter()
                .map(|(state, count)| format!("{} {count}", state.label()))
                .collect::<Vec<_>>()
                .join("、");
            text.push_str(&format!("{counts}。"));
        }
        if self.marked_items > 0 && !summary {
            text.push_str(&format!(
                "个人标记 {} 项，已隐藏 {} 项，需复查 {} 项。",
                self.marked_items, self.hidden_items, self.review_items
            ));
        }
        if self.recovered_items != 0 {
            text.push_str(&format!(
                "另从窗口外找回 {} 个标记事项。",
                self.recovered_items
            ));
        }
        if self.unavailable_marks != 0 {
            text.push_str(&format!(
                "有 {} 个标记的原文已变更或不可用，无法完整核对。",
                self.unavailable_marks
            ));
        }
        if self.checkpoint_gap == Some(true) {
            if let Some(count) = self.pending_sessions {
                text.push_str(&format!(
                    "检查点后有 {count} 个新增或更新的会话在扫描范围外，可能漏项。用 --catch-up 补查。"
                ));
            } else {
                text.push_str("旧检查点缺少会话指纹，无法确认窗口外是否有变化。");
            }
        } else if self.more_sessions && self.catch_up != Some(true) {
            text.push_str("还有更早的会话未查。");
        }
        if self.limited_sessions != 0 {
            text.push_str(&format!(
                "有 {} 个会话仅覆盖部分消息。",
                self.limited_sessions
            ));
        }
        text.push('\n');
        text
    }
}

// Remove presentation and explicit status labels, never the version,
// target device, path or other identifying words within the subject.
pub(super) fn subject(text: &str) -> String {
    static LEAD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)^
        (?:[-*•·\#]+\s+|\d{1,2}[.)、]\s+|\[[\sx-]\]\s+|(?:待验证|待回归|待确认|待核实|待处理|已完成|pending|todo)\s*[:：]\s*|
        (?:仍需|还需|尚待|需要|还需要)(?:验证|回归|确认|核实|测试)\s*[:：]?\s*)+").unwrap()
    });
    static TAIL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:还需要|仍需要|尚需|需要|还要|有待)(?:验证|回归|测试|核实|确认)[。！.!]*$")
            .unwrap()
    });
    let line = text.replace("**", "").replace('`', "");
    let line = LEAD.replace(&line, "");
    let subject = super::status::subject(&TAIL.replace(&line, ""));
    subject.trim_matches(['：', ':', ' ']).replace(" 的", " ")
}

// A generic outcome without an explicit subject is not a cross-session link.
pub(super) fn ambiguous(key: &str) -> bool {
    key.chars().count() < 2
        || matches!(
            key,
            "真机"
                | "模拟器"
                | "本地"
                | "线上"
                | "它"
                | "这个"
                | "该项"
                | "全部"
                | "device"
                | "simulator"
                | "it"
                | "this"
                | "all"
        )
}

fn informative(s: &str) -> bool {
    static BOILERPLATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)^
            (?:[\s*\#\-•]+)?
            (?:(?:举例|示例|例如|比如|假设|假如|如果|若|example\b|e\.g\.|if\b)
            |(?:最终|最终决定|决定|结论|下一步|待处理|待验证|待确认|待回归|待核实|已完成|验证通过|测试通过|尚未验证|decision|conclusion|todo|pending|next\s+steps?)[\s*：:。.!！]*$)").unwrap()
    });
    !BOILERPLATE.is_match(s)
}

fn recent_turns<'a>(
    rec: &'a SourceRecordRow,
    range: DecisionRange,
    anchors: Option<&[&marks::Anchor]>,
) -> (Vec<(crate::model::Turn, &'a str)>, bool) {
    let mut limited = rec.truncated_messages != 0 || rec.unsupported_messages != 0;
    let mut recent = Vec::new();
    let mut remaining = MAX_BYTES;
    // Only inspect complete messages. Cutting a prompt or a fenced example
    // in half could turn a quoted claim into a current verification.
    for mut turn in source_turns(rec).rev() {
        if anchors.is_some_and(|list| {
            !list
                .iter()
                .any(|a| a.role == turn.role && a.index == turn.index)
        }) {
            continue;
        }
        let Some(text) = source_text(rec, &mut turn, range) else {
            continue;
        };
        if anchors.is_none() && (recent.len() == MAX_MESSAGES || text.len() > remaining) {
            limited = true;
            break;
        }
        if text.len() > MAX_BYTES {
            continue;
        }
        remaining = remaining.saturating_sub(text.len());
        recent.push((turn, text));
    }
    recent.reverse();
    (recent, limited)
}

fn collect(
    rec: &SourceRecordRow,
    cwd: &str,
    range: DecisionRange,
    report: &mut DecisionReport,
    anchors: Option<&[&marks::Anchor]>,
    previous: Option<&checkpoint::MessageHistory>,
    index: Option<&spans::Index>,
) -> bool {
    let id = Redactor::redact_inplace(&rec.canonical_id);
    let (recent, mut limited) = recent_turns(rec, range, anchors);
    let indexed = index.and_then(|entry| entry.verified(&recent));
    for (n, (turn, text)) in recent.into_iter().enumerate() {
        let mut picks: Vec<(Pick, std::ops::Range<usize>)> = Vec::new();
        let extracted;
        let spans = if let Some(rows) = &indexed {
            &rows[n]
        } else {
            extracted = spans::classify(turn, text);
            &extracted
        };
        for &(kind, start, end) in spans {
            if picks.len() >= 64 {
                report.truncated = true;
                limited = true;
                break;
            }
            let pick = Pick::new(kind, start, &text[start..end], (true, false));
            if !picks
                .iter()
                .any(|(old, _)| old.kind == kind && old.quote == pick.quote)
            {
                picks.push((pick, start..end));
            }
        }
        let known = previous.is_some_and(|h| h.contains(&rec.canonical_id, turn, text));
        report.events.extend(
            picks
                .into_iter()
                .map(|(p, span)| {
                    let mut event = p.event(rec, &id, cwd, turn, text);
                    if let Some(query) = &report.inbox_query {
                        event.query_match = query.locate(&mut event, &rec.canonical_id, text, span);
                    }
                    if known {
                        event.since_checkpoint = Some(false);
                    }
                    event
                })
                .filter(|e| {
                    anchors.is_none_or(|list| {
                        let hash = marks::digest(&[&e.reference]);
                        list.iter().any(|a| {
                            a.reference == hash && a.role == turn.role && a.index == turn.index
                        })
                    })
                }),
        );
    }
    limited
}

// Relative paths and aliases resolve before hashing. A different project,
// source or time filter must not learn about a missing mark in another scope.
fn scope_key(cfg: &Config, opts: &SearchOptions) -> String {
    let name = match Workspace::history(cfg, opts.cwd.as_deref().unwrap_or_default()) {
        Workspace::All => String::new(),
        Workspace::Segment(s) => format!("segment:{s}"),
        Workspace::Single { roots, excluded } => match roots.as_slice() {
            [root] => format!("single:{root}\0{}", excluded.join("\0")),
            _ => format!(
                "single-alias:{}\0\0{}",
                roots.join("\0"),
                excluded.join("\0")
            ),
        },
        Workspace::Roots(mut roots) => {
            roots.sort();
            roots.dedup();
            format!("roots:{}", roots.join("\0"))
        }
    };
    marks::digest(&[
        &name,
        &opts
            .agent
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase(),
        opts.since.as_deref().unwrap_or_default().trim(),
        opts.tag.as_deref().unwrap_or_default(),
    ])
}

// Search scoped session identities only. Load an old transcript only when
// it owns a missing reference, and retain just the sealed turns from the mark.
fn recover(
    db: &Database,
    bindings: &Bindings,
    filters: &SearchFilters<'_>,
    report: &mut DecisionReport,
    marks: &Marks,
    scope: &str,
    undo: bool,
) -> Result<(usize, usize)> {
    if marks.origins(undo).next().is_none() {
        return Ok((0, 0));
    }
    let present: HashSet<_> = report
        .events
        .iter()
        .map(|e| marks::digest(&[&e.reference]))
        .collect();
    let mut wanted: HashMap<&str, Vec<_>> = HashMap::new();
    for origin in marks.origins(undo) {
        for a in &origin.anchors {
            if !present.contains(&a.reference) {
                wanted.entry(&a.session).or_default().push(a);
            }
        }
    }
    if wanted.is_empty() {
        return Ok((0, 0));
    }
    let start = report.events.len();
    let hints: Vec<_> = wanted
        .values()
        .filter_map(|v| v.iter().find_map(|a| a.doc_id))
        .collect();
    // Validate each hint in the original SQL scope. Only older marks and
    // stale row IDs need the second pass over all eligible identities.
    for ids in [Some(hints.as_slice()), None] {
        if wanted.is_empty() || ids.is_some_and(<[i64]>::is_empty) {
            continue;
        }
        let rows = crate::recall::session_rows(db, filters, i64::MAX as usize, 0, ids)?;
        // Without a usable hint, most IDs already match the archived form.
        // Narrow by hash before running the redactor on thousands of rows.
        // Always verify the rendered identity, including on the fallback pass.
        for narrow in [true, false] {
            if wanted.is_empty() || (ids.is_some() && narrow) {
                continue;
            }
            for (_, id, cwd) in &rows {
                let cwd = bindings.get(id).unwrap_or(cwd);
                if narrow && !wanted.contains_key(marks::digest(&[cwd, id]).as_str()) {
                    continue;
                }
                let cwd = Redactor::redact_inplace(cwd);
                let hash = marks::digest(&[&cwd, &Redactor::redact_inplace(id)]);
                let Some(anchors) = wanted.remove(hash.as_str()) else {
                    continue;
                };
                if let Some(rec) = db.load_winning_source_record(id)? {
                    collect(
                        &rec,
                        &cwd,
                        filters.range,
                        report,
                        Some(&anchors),
                        None,
                        None,
                    );
                }
                if wanted.is_empty() {
                    break;
                }
            }
        }
    }
    let added: HashSet<_> = report.events[start..]
        .iter()
        .map(|e| marks::digest(&[&e.reference]))
        .collect();
    let mut recovered = 0;
    let mut unavailable = 0;
    for origin in marks.origins(undo) {
        if origin.scope == scope
            && origin
                .anchors
                .iter()
                .any(|a| !present.contains(&a.reference) && !added.contains(&a.reference))
        {
            unavailable += 1;
        }
        if origin.anchors.iter().any(|a| added.contains(&a.reference)) {
            recovered += 1;
        }
    }
    Ok((recovered, unavailable))
}

pub fn project_inbox(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
    state: Option<DecisionStatus>,
    cursor: Option<&DecisionCursor>,
) -> Result<DecisionReport> {
    inbox_page(cfg, root, opts, budget, state, InboxView::Active, cursor)
}

enum Scan<'a> {
    Recent,
    Save(
        &'a mut checkpoint::Snapshot,
        Option<&'a checkpoint::Snapshot>,
    ),
    Changes(&'a checkpoint::Snapshot, bool),
}

fn scan(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    report: &mut DecisionReport,
    marks: &Marks,
    mode: Scan<'_>,
    undo: bool,
) -> Result<InboxCoverage> {
    ensure!(
        opts.query.is_empty() && opts.offset == 0,
        "inbox uses InboxFilter::with_query for phrases and cursors instead of offsets"
    );
    ensure!(
        opts.cwd.as_deref().is_some_and(|s| !s.trim().is_empty()),
        "cwd is required"
    );
    ensure!(
        (1..=MAX_SESSIONS).contains(&opts.limit),
        "limit must be between 1 and 64"
    );
    let start = Instant::now();
    let range = DecisionRange::parse(opts.since.as_deref(), None)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let bindings = Bindings::load(&db)?;
    let workspace = Workspace::history(cfg, opts.cwd.as_deref().unwrap_or_default());
    let filters = SearchFilters {
        range,
        agent: opts.agent.as_deref(),
        scope: workspace.scope(&db, &bindings)?,
        tag: opts.tag.as_deref(),
    };
    let mut coverage = InboxCoverage {
        scanned_sessions: 0,
        more_sessions: false,
        limited_sessions: 0,
        recovered_items: 0,
        unavailable_marks: 0,
        total_items: 0,
        by_status: BTreeMap::new(),
        multiple_directories: false,
        state: None,
        view: InboxView::Active,
        show_ids: None,
        compact: None,
        matching_evidence: None,
        empty: None,
        all_terms: None,
        any_term: None,
        term_counts: Vec::new(),
        has_checkpoint: None,
        checkpoint_at: None,
        checkpoint_gap: None,
        pending_sessions: None,
        reason: None,
        catch_up: None,
        extra_sessions: None,
        remaining_items: None,
        unchanged: HashSet::new(),
        marked_items: 0,
        hidden_items: 0,
        review_items: 0,
        cross_session_items: 0,
    };
    let baseline = if let Scan::Changes(last, _) = &mode {
        Some(*last)
    } else {
        None
    };
    let hits = match mode {
        Scan::Save(..) | Scan::Changes(..) => {
            checkpoint::window(&db, &bindings, &filters, opts.limit, mode, &mut coverage)?
        }
        _ => {
            let rows = recent_sessions(&db, &filters, opts.limit + 1, 0)?;
            coverage.more_sessions = rows.len() > opts.limit;
            rows.into_iter()
                .take(opts.limit)
                .map(|(_, id, cwd)| (id, cwd))
                .collect()
        }
    };
    report.timings_us.session_query = start.elapsed().as_micros();
    let start = Instant::now();
    let mut first_cwd = None;
    // Batch database reads, not the rendered items. A later success in a
    // different batch must be considered before a failure can be shown.
    let indexed = spans::available(&db)?;
    for batch in hits.chunks(opts.limit) {
        let ids: Vec<_> = batch.iter().map(|(id, _)| id.as_str()).collect();
        let hints = if indexed {
            spans::batch(&db, &ids)?
        } else {
            Vec::new()
        };
        db.visit_winners(&ids, |index, rec| {
            let (id, cwd) = &batch[index];
            let cwd = bindings.get(id).unwrap_or(cwd);
            let previous = baseline.and_then(|s| s.history(id, cwd));
            let cwd = Redactor::redact_inplace(cwd);
            coverage.multiple_directories |= first_cwd.get_or_insert_with(|| cwd.clone()) != &cwd;
            coverage.limited_sessions += usize::from(collect(
                &rec,
                &cwd,
                range,
                report,
                None,
                previous,
                hints.get(index).and_then(Option::as_ref),
            ));
            coverage.scanned_sessions += 1;
        })?;
    }
    if coverage.scanned_sessions < hits.len() {
        coverage.limited_sessions += hits.len() - coverage.scanned_sessions;
        report.truncated = true;
    }
    report.candidates = hits.into_iter().map(|(id, _)| id).collect();
    report.timings_us.read_evidence = start.elapsed().as_micros();
    let start = Instant::now();
    (coverage.recovered_items, coverage.unavailable_marks) = recover(
        &db,
        &bindings,
        &filters,
        report,
        marks,
        &scope_key(cfg, opts),
        undo,
    )?;
    report.timings_us.mark_lookup = start.elapsed().as_micros();
    coverage.multiple_directories |= report
        .events
        .iter()
        .any(|event| Some(&event.cwd) != first_cwd.as_ref());
    report.order();
    report.prepare_status(None);
    Ok(coverage)
}

// Both kinds of personal writes resolve the scope under the build lock.
fn write_guard(root: &Path, force: bool) -> Result<KbLockGuard> {
    let guard = KbLockGuard::acquire(root)?;
    match check_gate_locked(root, force, None) {
        GateCheck::Allowed => Ok(guard),
        GateCheck::Corrupt(reason)
        | GateCheck::Uninitialized(reason)
        | GateCheck::Dormant(reason) => anyhow::bail!("{reason}"),
    }
}

pub fn update_inbox(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    id: &InboxId,
    change: InboxChange,
) -> Result<InboxUpdate> {
    update_inbox_in_scope(cfg, root, opts, id, change, false)
}

pub fn update_inbox_in_scope(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    id: &InboxId,
    change: InboxChange,
    catch_up: bool,
) -> Result<InboxUpdate> {
    let _guard = write_guard(root, opts.force_gate)?;
    let last = if catch_up {
        Some(checkpoint::baseline(cfg, root, opts)?.context("本范围尚未保存检查点，无法补查。")?)
    } else {
        None
    };
    let mut report = DecisionReport::default();
    let mut marks = Marks::load(root)?;
    scan(
        cfg,
        root,
        opts,
        &mut report,
        &marks,
        last.as_ref()
            .map_or(Scan::Recent, |snapshot| Scan::Changes(snapshot, true)),
        matches!(change, InboxChange::Undo),
    )?;
    let mut items = report
        .items
        .take()
        .unwrap()
        .into_iter()
        .filter(|it| it.inbox.as_ref().is_some_and(|item| item.item_id == *id));
    let target = items
        .next()
        .context("item missing or evidence changed, refresh inbox in the original scope")?;
    ensure!(items.next().is_none(), "ambiguous inbox item");
    let mut item = target.inbox.unwrap();
    let origin = marks::Origin::capture(
        &Database::open_readonly(root)?,
        scope_key(cfg, opts),
        &report,
        &target.evidence,
    )?;
    let now = Utc::now().timestamp();
    marks.change(root, &item, change, origin, now)?;
    marks.apply(&mut item, now);
    Ok(item)
}

pub fn inbox_page(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
    state: Option<DecisionStatus>,
    view: InboxView,
    cursor: Option<&DecisionCursor>,
) -> Result<DecisionReport> {
    let filter = InboxFilter::new(Some(view), state, None, false)?;
    filtered_inbox_page(cfg, root, opts, budget, filter, cursor)
}

#[derive(Clone)]
pub struct InboxFilter {
    view: Option<InboxView>,
    item: Option<InboxId>,
    show_ids: bool,
    state: Option<DecisionStatus>,
    reason: Option<ChangeReason>,
    catch_up: bool,
    summary: bool,
    compact: bool,
    query: Option<InboxQuery>,
}

impl InboxFilter {
    pub fn new(
        view: Option<InboxView>,
        state: Option<DecisionStatus>,
        reason: Option<ChangeReason>,
        catch_up: bool,
    ) -> Result<Self> {
        let view = if catch_up || reason.is_some() {
            ensure!(
                view.is_none_or(|v| v == InboxView::Changes),
                "catch_up and reason require the changes view"
            );
            Some(InboxView::Changes)
        } else {
            view
        };
        Ok(Self {
            item: None,
            show_ids: false,
            view,
            state,
            reason,
            catch_up,
            summary: false,
            compact: false,
            query: None,
        })
    }

    pub fn with_item(mut self, item: Option<InboxId>, show_ids: bool) -> Self {
        self.item = item;
        self.show_ids = show_ids;
        self
    }

    pub fn with_query(mut self, query: Option<InboxQuery>) -> Self {
        self.query = query;
        self
    }

    pub fn with_compact(mut self, enabled: bool) -> Self {
        self.compact = enabled;
        self
    }

    pub fn with_summary(mut self, enabled: bool) -> Self {
        self.summary = enabled;
        self
    }
}

pub fn filtered_inbox_page(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
    filter: InboxFilter,
    cursor: Option<&DecisionCursor>,
) -> Result<DecisionReport> {
    let InboxFilter {
        view,
        item: target,
        show_ids,
        state,
        reason,
        catch_up,
        summary,
        compact,
        query,
    } = filter;
    ensure!(
        !compact || (!summary && target.is_none()),
        "compact cannot be combined with summary or item"
    );
    ensure!(
        !summary || (cursor.is_none() && target.is_none()),
        "summary cannot be combined with cursor or item"
    );
    // A phrase can match a previous failure of a now verified item. Include
    // closed and marked history unless the caller requested a specific view.
    let view = view.unwrap_or(if target.is_some() || query.is_some() {
        InboxView::All
    } else {
        InboxView::Active
    });
    ensure!(budget > 0, "max_tokens must be positive");
    let start = Instant::now();
    let _lock = KbReadLock::acquire(root)?;
    let mut report = DecisionReport {
        inbox_query: query,
        ..DecisionReport::default()
    };
    report.snapshot =
        crate::recall::IndexSnapshot::measured(cfg, root, &mut report.timings_us.sources)?;
    let marks = Marks::load(root)?;
    let last = if view == InboxView::Changes {
        let clock = Instant::now();
        let snapshot = checkpoint::baseline(cfg, root, opts)?;
        report.timings_us.checkpoint_read = clock.elapsed().as_micros();
        snapshot
    } else {
        None
    };
    ensure!(
        last.is_some() || (!catch_up && reason.is_none()),
        "本范围尚未保存检查点，请先用 --since-last 查看本批事项。"
    );
    let mode = last
        .as_ref()
        .map_or(Scan::Recent, |snapshot| Scan::Changes(snapshot, catch_up));
    let mut coverage = scan(cfg, root, opts, &mut report, &marks, mode, false)?;
    coverage.show_ids = show_ids.then_some(true);
    coverage.compact = compact.then_some(true);
    coverage.reason = reason;
    coverage.state = state;
    coverage.view = view;
    let now = Utc::now().timestamp();
    if let Some(query) = &report.inbox_query {
        coverage.all_terms = (query.mode == query::QueryMode::All).then_some(true);
        coverage.any_term = (query.mode == query::QueryMode::Any).then_some(true);
        coverage.matching_evidence = Some(0);
    }
    let diagnose = coverage.all_terms == Some(true)
        && target.is_none()
        && !report.events.iter().any(|e| e.query_match.is_some());
    for item in report.items.as_mut().unwrap() {
        if report.inbox_query.is_some() {
            let hits = item
                .evidence
                .iter()
                .filter(|&&i| report.events[i].query_match.is_some())
                .count();
            item.matching_evidence = Some(hits);
            if hits == 0 && !diagnose {
                continue;
            }
        }
        let personal = item.inbox.as_mut().unwrap();
        marks.apply(personal, now);
        // For diagnostics we need the mark to evaluate visibility, but an
        // unmatched item must never increment the displayed mark counts.
        if diagnose {
            continue;
        }
        coverage.marked_items += usize::from(personal.personal.is_some());
        coverage.hidden_items += usize::from(personal.hidden);
        coverage.review_items += usize::from(personal.needs_review);
    }
    if view == InboxView::Changes {
        checkpoint::compare(last.as_deref(), &mut report, &mut coverage, now);
    }
    // Filter only after comparing the entire revision against marks and the
    // checkpoint. A match in an old failure must retain a subsequent success.
    let mut empty = InboxEmpty::default();
    let mut found = 0u64;
    let mut most_in_item = 0;
    report.retain_items(|item, events| {
        if !diagnose && item.matching_evidence == Some(0) {
            return false;
        }
        let count = usize::from(!diagnose);
        empty.matched_items += count;
        if state.is_some_and(|expected| expected != item.status) {
            empty.excluded_by_state += count;
            return false;
        }
        let personal = item.inbox.as_ref().unwrap();
        if target.as_ref().is_some_and(|id| id != &personal.item_id) {
            return false;
        }
        if reason.is_some() && reason != personal.change_reason {
            empty.excluded_by_reason += count;
            return false;
        }
        let visible = match view {
            InboxView::Active | InboxView::Changes => {
                (coverage.has_checkpoint != Some(true) || personal.change_reason.is_some())
                    && !personal.hidden
                    && (state.is_some()
                        || personal.needs_review
                        || !matches!(
                            item.status,
                            DecisionStatus::Verified | DecisionStatus::Decided
                        ))
            }
            InboxView::Marked => personal.personal.is_some(),
            InboxView::Review => personal.needs_review,
            InboxView::All => true,
        };
        if diagnose {
            if visible {
                let words = item
                    .evidence
                    .iter()
                    .fold(0, |bits, &i| bits | events[i].partial_terms);
                found |= words;
                most_in_item = most_in_item.max(words.count_ones());
            }
            return false;
        }
        empty.excluded_by_view += usize::from(!visible);
        visible
    });
    if target.is_some() {
        ensure!(report.items.as_ref().unwrap().len() == 1,
            "item missing or evidence changed, refresh inbox in the original scope / 当前范围找不到对应版本，请按原条件重新查询待办");
        report.prepare_detail(&mut coverage);
    } else if report.inbox_query.is_some() {
        report.check_order();
    }
    let items = report.items.as_mut().unwrap();
    coverage.total_items = items.len();
    if let Some(query) = report.inbox_query.as_ref().filter(|_| items.is_empty()) {
        if diagnose {
            empty.terms = query.diagnose(found, most_in_item);
        }
        coverage.empty = Some(empty.finish(&coverage, report.truncated));
    }
    // Surface the latest dated item in each class, so a large backlog of
    // checks cannot bury the only recent change of requirements.
    let mut latest = BTreeMap::new();
    for item in items.iter() {
        if let (Some(total), Some(hits)) = (&mut coverage.matching_evidence, item.matching_evidence)
        {
            *total += hits;
        }
        *coverage.by_status.entry(item.status).or_default() += 1;
        let session = &report.events[item.evidence[0]].session_id;
        coverage.cross_session_items += usize::from(
            item.evidence
                .iter()
                .any(|&i| report.events[i].session_id != *session),
        );
        let last = *item.evidence.last().unwrap();
        if report.events[last].origin.ts.is_some() {
            latest.entry(item.status).or_insert(last);
        }
    }
    items.sort_by_key(|item| {
        let last = *item.evidence.last().unwrap();
        std::cmp::Reverse((
            matches!(
                item.inbox.as_ref().unwrap().change_reason,
                Some(ChangeReason::NewPending | ChangeReason::UserUpdate | ChangeReason::Due)
            ) || (coverage.has_checkpoint == Some(true) && item.status == DecisionStatus::Changed),
            item.inbox.as_ref().unwrap().needs_review,
            latest.get(&item.status) == Some(&last),
            report.events[last].origin.ts.is_some(),
            last,
        ))
    });
    if catch_up && !summary && target.is_none() {
        // Reserve space for the largest possible remaining count before layout.
        coverage.remaining_items = Some(coverage.total_items);
    }
    if let Some(query) = report
        .inbox_query
        .as_ref()
        .filter(|q| q.mode == query::QueryMode::Any)
    {
        coverage.term_counts = query.term_counts(items, &report.events);
    }
    let evidence_before_layout = report.events.len();
    report.coverage = Some(coverage);
    if summary {
        summary::summarize(&mut report, budget);
    } else {
        if compact {
            summary::compact(&mut report);
        }
        report.paginate(root, opts, budget, PageRequest::One(cursor))?;
    }
    // Compact and summary rows keep just one quote. Detail pages can even
    // contain a matching item's history without any of its matching quotes.
    let counts = &mut report.coverage.as_mut().unwrap().term_counts;
    if !counts.is_empty() && report.events.len() != evidence_before_layout {
        query::count_shown(counts, report.items.as_ref().unwrap(), &report.events);
    }
    report.timings_us.total = start.elapsed().as_micros();
    Ok(report)
}
