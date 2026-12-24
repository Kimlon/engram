//! A cursor addresses a prefix of a deterministic priority order. Display
//! order remains chronological. Changing the budget never changes the prefix.
use super::{
    DecisionReport, ItemDetail, Kind, SearchOptions, MAX_CLI_TOKENS, MAX_MCP_TOKENS, NOTICE,
    PARTIAL, UNCERTAIN,
};
use crate::extract::est_tokens;
use anyhow::{ensure, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    str::FromStr,
};

#[derive(Debug, Clone)]
pub struct DecisionCursor {
    offset: usize,
    check: String,
}

impl FromStr for DecisionCursor {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let invalid = "invalid decision cursor";
        ensure!(s.len() == 36 && s.starts_with("p1-"), invalid);
        let (pos, check) = s[3..]
            .split_once('-')
            .ok_or_else(|| anyhow::anyhow!(invalid))?;
        ensure!(
            pos.len() == 8
                && check.len() == 24
                && pos
                    .bytes()
                    .chain(check.bytes())
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            invalid
        );
        let offset = usize::from_str_radix(pos, 16)?;
        ensure!(offset > 0, invalid);
        Ok(Self {
            offset,
            check: check.to_owned(),
        })
    }
}

pub(super) enum PageRequest<'a> {
    One(Option<&'a DecisionCursor>),
    All,
}

fn continuation(cursor: &str) -> String {
    format!("{PARTIAL}续查 --cursor {cursor}\n")
}

/// Counts concern only extracted evidence in the requested view. Source gaps
/// can coexist with a continuation and persist after the last page.
#[derive(Serialize)]
pub struct DecisionPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub kinds: BTreeSet<Kind>,
    pub total_evidence: usize,
    /// All selected categories, including zeros, for a multi-kind timeline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_by_kind: Option<BTreeMap<Kind, usize>>,
    pub shown_evidence: usize,
    pub remaining_evidence: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_items: Option<usize>,
    /// Only the timeline is paged by event. Status pages keep items intact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_by_kind: Option<BTreeMap<Kind, usize>>,
    /// Counts before kind filtering, only for a filter with no matching events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_by_kind: Option<BTreeMap<Kind, usize>>,
    pub source_partial: bool,
    /// Budget to read through the end starting at the request's original cursor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_max_tokens: Option<usize>,
    /// Budget to read only the suffix addressed by next_cursor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_page_tokens: Option<usize>,
}

pub(super) fn count_kinds(kinds: impl Iterator<Item = Kind>) -> BTreeMap<Kind, usize> {
    let mut counts = BTreeMap::new();
    for kind in kinds {
        *counts.entry(kind).or_default() += 1;
    }
    counts
}

pub(super) fn kind_counts_text(counts: &BTreeMap<Kind, usize>) -> String {
    counts
        .iter()
        .map(|(k, n)| format!("{} {n}", k.label()))
        .collect::<Vec<_>>()
        .join("、")
}

impl DecisionPage {
    fn notice(&self, cursor: Option<&str>, min: Option<usize>) -> String {
        let mut text = String::new();
        if self.source_partial {
            text.push_str("来源不完整。\n");
        }
        if self.kind.is_some() || !self.kinds.is_empty() {
            let all = self.kinds.len() == Kind::ALL.len();
            let selected = if all {
                "全部类型".to_owned()
            } else {
                self.kind
                    .iter()
                    .chain(&self.kinds)
                    .map(|kind| kind.label())
                    .collect::<Vec<_>>()
                    .join("、")
            };
            if let Some(counts) = &self.available_by_kind {
                if counts.is_empty() {
                    text.push_str(&format!("当前范围未提取到相关证据（已选{}）。\n", selected));
                } else {
                    text.push_str(&format!(
                        "未找到{}。同一范围还有{}。可更换类型后从首页重查。\n",
                        selected,
                        kind_counts_text(counts)
                    ));
                }
                return text;
            }
            let missing = self
                .total_by_kind
                .iter()
                .flatten()
                .filter_map(|(kind, &n)| (n == 0).then_some(kind.label()))
                .collect::<Vec<_>>();
            if all || !missing.is_empty() {
                text.push_str(&format!("已选{selected}。"));
            } else {
                text.push_str(&format!("仅显示{selected}。"));
            }
            if !missing.is_empty() {
                text.push_str(&format!("当前范围未提取到{}。", missing.join("、")));
            }
            text.push('\n');
        }
        if cursor.is_some() || min.is_some() {
            text.push_str(&format!("余 {} 条", self.remaining_evidence));
            if let Some(items) = self.remaining_items {
                text.push_str(&format!("（{items} 项）"));
            }
        }
        if let Some(cursor) = cursor {
            text.push_str(&format!("，续查 --cursor {cursor}\n"));
        } else if let Some(min) = min {
            if min > MAX_CLI_TOKENS {
                text.push_str("，单项超出预算上限。请缩小范围或换用时间线重查。\n");
            } else {
                let cli = if min > MAX_MCP_TOKENS {
                    "仅 CLI 可"
                } else {
                    "请"
                };
                text.push_str(&format!(
                    "，预算不足。{cli}从本页重试，至少需要 {min} Token。\n"
                ));
            }
        }
        text
    }

    // Optional advice must never displace evidence or its continuation.
    pub(super) fn append_hint(&self, text: &mut String, budget: usize, min: Option<usize>) {
        if self.remaining_evidence == 0 || min.is_some_and(|n| n > MAX_CLI_TOKENS) {
            return;
        }
        let mut room = budget.saturating_sub(est_tokens(text));
        let mut append = |hint: &str| {
            let cost = est_tokens(hint);
            if cost > room {
                return false;
            }
            text.push_str(hint);
            room -= cost;
            true
        };
        let cli = |n| {
            if n > MAX_MCP_TOKENS {
                "（仅 CLI）"
            } else {
                ""
            }
        };
        if let Some(n) = self.next_page_tokens {
            if !append(&format!("续读至末尾用 --max-tokens {n}{}。", cli(n))) {
                append(&format!("续读 {n} Token{}。", cli(n)));
            }
            if n > MAX_MCP_TOKENS {
                append("MCP 请逐页续查。");
            }
        } else if self.shown_evidence > 0 {
            append("请按游标逐页续查。");
        }
        if let Some(counts) = &self.remaining_by_kind {
            append(&format!("余下{}。", kind_counts_text(counts)));
        }
        if let Some(n) = self.suggested_max_tokens {
            append(&format!("从本页读完用 --max-tokens {n}{}。", cli(n)));
        }
    }
}

#[derive(Clone, Copy)]
struct Row {
    index: usize,
    group: usize,
    heading: usize,
    cost: usize,
}

impl Row {
    fn tokens(&mut self, report: &DecisionReport) -> usize {
        if self.cost == 0 {
            let item = &report.items.as_ref().unwrap()[self.index];
            self.cost = est_tokens(&report.item_text(item));
        }
        self.cost
    }
}

impl DecisionReport {
    // This checksum detects a stale position or a changed request. It is
    // neither an access token nor a serialized copy of private search terms.
    fn page_digest(&self, root: &Path, opts: &SearchOptions) -> Result<Sha256> {
        let mut digest = digest_io::IoWrapper(Sha256::new());
        let db = root.join("_system/engram.db").metadata()?;
        serde_json::to_writer(
            &mut digest,
            &(
                env!("CARGO_PKG_VERSION"),
                root.canonicalize()?,
                db.modified()?,
                db.len(),
                &self.snapshot.checked_at,
                (
                    &opts.query,
                    &opts.cwd,
                    &opts.agent,
                    &opts.since,
                    self.before,
                    &opts.tag,
                    opts.limit,
                    opts.offset,
                    opts.use_synonyms,
                ),
                self.inbox_query
                    .as_ref()
                    .map(|query| query.literal.as_str()),
                &self.coverage,
                // Include even selected kinds without hits, not just the surviving events.
                self.page.as_ref().map(|page| (page.kind, &page.kinds)),
                &self.candidates,
                &self.events,
                &self.items,
                &self.detail,
                self.truncated,
            ),
        )?;
        Ok(digest.0)
    }

    pub(super) fn page_notice(&self) -> String {
        if let Some(page) = &self.page {
            page.notice(self.next_cursor.as_deref(), self.min_tokens)
        } else if let Some(cursor) = &self.next_cursor {
            continuation(cursor)
        } else if let Some(min) = self.min_tokens {
            format!("请从本页重试，至少需要 {min} Token。\n")
        } else if self.truncated {
            PARTIAL.to_owned()
        } else {
            String::new()
        }
    }

    fn layout(&self) -> (usize, Vec<Row>) {
        if let Some(items) = self.items.as_ref().filter(|_| self.detail.is_none()) {
            let rows = items
                .iter()
                .enumerate()
                .map(|(index, _)| Row {
                    index,
                    group: index,
                    heading: 0,
                    // Status rows are independent. Defer formatting until needed.
                    cost: 0,
                })
                .collect();
            return (est_tokens(&self.status_intro()), rows);
        }

        let mut rows = Vec::with_capacity(self.events.len());
        for (group, events) in self.groups().enumerate() {
            let heading = if self.detail.is_some() {
                est_tokens(&format!("{}\n", events[0].session_id))
            } else {
                est_tokens(&events[0].heading())
            };
            for event in events {
                rows.push(Row {
                    index: rows.len(),
                    group,
                    heading,
                    cost: est_tokens(&event.line()),
                });
            }
        }
        if self.detail.is_some() {
            // Page a single item's original statements in source time order.
            // Its resolved status, identity and totals are repeated on each page.
            let item = &self.items.as_ref().unwrap()[0];
            let intro = est_tokens(&self.status_intro())
                + est_tokens(&self.item_heading(item))
                + est_tokens(&ItemDetail::longest_notice(rows.len()));
            return (intro, rows);
        }
        let intro = est_tokens(&self.scope_notice())
            + est_tokens(NOTICE)
            + if self.uncertain_order {
                est_tokens(UNCERTAIN)
            } else {
                0
            };
        let mut order = Vec::with_capacity(rows.len());
        let mut seen = vec![false; rows.len()];
        let mut first_update = None;
        for kind in [
            Kind::UserUpdate,
            Kind::Pending,
            Kind::Decision,
            Kind::Request,
            Kind::Implementation,
            Kind::Verification,
            Kind::Artifact,
        ] {
            let mut matching = self
                .events
                .iter()
                .enumerate()
                .filter(|(_, e)| e.kind == kind && e.origin.ts.is_some());
            if let Some((i, _)) = if kind == Kind::Request {
                matching.next()
            } else {
                matching.next_back()
            } {
                order.push(&rows[i]);
                seen[i] = true;
            }
            if kind == Kind::UserUpdate {
                // The latest correction was consumed above. Keep the first
                // distinct one after all other kinds have had a turn.
                first_update = matching.next().map(|(i, _)| i);
            }
        }
        if let Some(i) = first_update {
            order.push(&rows[i]);
            seen[i] = true;
        }
        order.extend(rows.iter().rev().filter(|row| !seen[row.index]));
        (intro, order.into_iter().copied().collect())
    }

    pub(super) fn paginate(
        &mut self,
        root: &Path,
        opts: &SearchOptions,
        budget: usize,
        request: PageRequest<'_>,
    ) -> Result<()> {
        let (intro, mut rows) = self.layout();
        // A continuation may verify one cursor and issue another. Hash the
        // complete unpaged result once; both offsets are bound to that result.
        let mut base = None;
        let mut checksum = |offset: usize| -> Result<String> {
            let hash = match &base {
                Some(hash) => hash,
                None => base.insert(self.page_digest(root, opts)?),
            };
            let digest = hash.clone().chain_update((offset as u64).to_le_bytes());
            Ok(hex::encode(digest.finalize())[..24].to_owned())
        };
        let start = match request {
            PageRequest::One(Some(cursor)) => {
                ensure!(
                    cursor.offset < rows.len() && cursor.check == checksum(cursor.offset)?,
                    "invalid or stale cursor, restart from the first page"
                );
                cursor.offset
            }
            _ => 0,
        };
        let last_notice = est_tokens(&self.page_notice());
        let placeholder = "0".repeat(36);
        // Use the unsliced totals as an upper bound on the digit count.
        let next_notice = est_tokens(&self.page.as_ref().map_or_else(
            || continuation(&placeholder),
            |page| page.notice(Some(&placeholder), None),
        ));
        // A match jump uses the same checked position as a normal continuation.
        // Reserve its text only when a matching event will remain on a later page.
        let last_match = (self.detail.is_some() && self.inbox_query.is_some())
            .then(|| {
                self.events
                    .iter()
                    .rposition(|event| event.query_match.is_some())
            })
            .flatten();
        let jump_notice = est_tokens(&ItemDetail::jump(&"0".repeat(36)));
        let notice = |end: usize| {
            next_notice
                + if last_match.is_some_and(|i| i >= end) {
                    jump_notice
                } else {
                    0
                }
        };
        let mut headings = vec![0; rows.len()];
        let mut end = start;
        let mut pages = 0;
        loop {
            pages += 1;
            let mut cost = intro;
            let mut next = end;
            // Reserve a full cursor on every non-final page. Only charge
            // each session heading once per contiguous chronological group.
            let count = rows.len();
            for (i, row) in rows.iter_mut().enumerate().skip(end) {
                cost += row.tokens(self);
                if headings[row.group] != pages {
                    cost += row.heading;
                    headings[row.group] = pages;
                }
                if cost + last_notice > budget {
                    break;
                }
                if cost + notice(i + 1) <= budget || i + 1 == count {
                    next = i + 1;
                }
            }
            if next == rows.len() {
                end = next;
                break;
            }
            if next == end {
                let row = &rows[end];
                let extra = if end + 1 == rows.len() {
                    last_notice
                } else {
                    notice(end + 1)
                };
                self.min_tokens = Some(intro + row.cost + row.heading + extra);
                self.truncated = true;
                break;
            }
            end = next;
            if let PageRequest::One(_) = request {
                let check = checksum(end)?;
                if let Some(last) = last_match.filter(|&i| i >= end) {
                    let at = (end..=last)
                        .find(|&i| self.events[i].query_match.is_some())
                        .unwrap();
                    let jump = checksum(at)?;
                    self.detail.as_mut().unwrap().next_match_cursor =
                        Some(format!("p1-{at:08x}-{jump}"));
                }
                self.next_cursor = Some(format!("p1-{end:08x}-{check}"));
                self.truncated = true;
                break;
            }
        }
        if rows.is_empty()
            && intro + last_notice > budget
            && self.coverage.as_ref().is_some_and(|c| c.empty.is_some())
        {
            self.min_tokens = Some(intro + last_notice);
            self.truncated = true;
        }
        self.pages = pages;
        // Count the overlapping suffixes in one backward pass. Each session
        // heading is charged once. Stop formatting rows beyond the CLI limit.
        let mut suggested = None;
        let mut after = None;
        if self.page.is_some() && end < rows.len() && matches!(request, PageRequest::One(_)) {
            let mut cost = intro + last_notice;
            headings.fill(0);
            for (i, row) in rows.iter_mut().enumerate().skip(start).rev() {
                cost += row.tokens(self);
                if headings[row.group] == 0 {
                    cost += row.heading;
                    headings[row.group] = 1;
                }
                if cost > MAX_CLI_TOKENS {
                    break;
                }
                if i == end && end != start {
                    after = Some(cost);
                }
            }
            suggested = (cost <= MAX_CLI_TOKENS).then_some(cost);
        }
        if let Some(page) = &mut self.page {
            page.suggested_max_tokens = suggested;
            page.next_page_tokens = after;
            if let Some(items) = &self.items {
                // A status row can contain several events from different sessions.
                page.shown_evidence = items[start..end].iter().map(|i| i.evidence.len()).sum();
                page.remaining_evidence = items[end..].iter().map(|i| i.evidence.len()).sum();
                page.remaining_items = Some(items.len() - end);
            } else {
                page.shown_evidence = end - start;
                page.remaining_evidence = rows.len() - end;
                // Rows are in page priority order, unlike the displayed events.
                page.remaining_by_kind = Some(count_kinds(
                    rows[end..].iter().map(|row| self.events[row.index].kind),
                ));
            }
        }
        if let Some(detail) = &mut self.detail {
            detail.offset = start;
            detail.shown = end - start;
            detail.remaining = rows.len() - end;
            let items = self.items.as_mut().unwrap();
            if start == end {
                items.clear();
                self.events.clear();
            } else if start > 0 || end < rows.len() {
                let item = &mut items[0];
                item.evidence_stats.as_mut().unwrap().omitted = rows.len() - detail.shown;
                item.evidence = item.evidence[start..end].to_vec();
                self.retain_items(|_, _| true);
            }
            return Ok(());
        }
        if let Some(remaining) = self
            .coverage
            .as_mut()
            .and_then(|c| c.remaining_items.as_mut())
        {
            *remaining = rows.len() - end;
        }
        if start != 0 || end != rows.len() {
            if self.items.is_some() {
                let mut positions = 0..;
                self.retain_items(|_, _| (start..end).contains(&positions.next().unwrap()));
            } else {
                let mut keep = vec![false; rows.len()];
                for row in &rows[start..end] {
                    keep[row.index] = true;
                }
                let mut flags = keep.into_iter();
                self.events.retain(|_| flags.next().unwrap());
            }
        }
        Ok(())
    }
}
