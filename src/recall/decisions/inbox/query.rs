//! Search only archived statements eligible for this inbox. A hit carries
//! its own source position, independent of the quote used for item identity.
use super::super::{Event, Redactor, StatusItem};
use anyhow::{ensure, Result};
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use std::{ops::Range, str::FromStr};

#[derive(Clone, Debug)]
pub struct InboxQuery {
    pub(in crate::recall::decisions) literal: String,
    pub(super) mode: QueryMode,
    terms: Vec<Term>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QueryMode {
    Phrase,
    All,
    Any,
}

#[derive(Clone, Debug)]
struct Term {
    position: usize,
    pattern: Regex,
}

impl FromStr for InboxQuery {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        Self::parse(raw, false)
    }
}

#[derive(Serialize)]
pub struct InboxExcerpt {
    pub text: String,
    pub reference: String,
}

#[derive(Serialize)]
pub struct InboxMatch {
    pub text: String,
    pub reference: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional: Vec<InboxExcerpt>,
    /// One-based first positions in the input, only for explicit any-term searches.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub term_positions: Vec<usize>,
    #[serde(skip)]
    pub(super) leading: bool,
    #[serde(skip)]
    pub(super) trailing: bool,
}

/// Counts overlap across terms. Position is in the original input, not
/// the deduplicated array, so it can be matched to InboxMatch::term_positions.
#[derive(Default, Serialize)]
pub struct TermCount {
    pub position: usize,
    pub items: usize,
    pub evidence: usize,
    pub shown_items: usize,
    pub shown_evidence: usize,
}

pub(super) fn count_shown(counts: &mut [TermCount], items: &[StatusItem], events: &[Event]) {
    // Input positions are 1..=64, including gaps left by repeated words.
    let mut index = [0; 64];
    for (i, count) in counts.iter_mut().enumerate() {
        index[count.position - 1] = i;
        count.shown_items = 0;
        count.shown_evidence = 0;
    }
    for item in items {
        let mut seen = 0u64;
        for &i in &item.evidence {
            let Some(hit) = &events[i].query_match else {
                continue;
            };
            for &position in &hit.term_positions {
                let count = &mut counts[index[position - 1]];
                let bit = 1u64 << (position - 1);
                count.shown_items += usize::from(seen & bit == 0);
                count.shown_evidence += 1;
                seen |= bit;
            }
        }
    }
}

impl InboxMatch {
    pub(in crate::recall::decisions) fn excerpts(&self) -> impl Iterator<Item = (&str, &str)> {
        std::iter::once((self.text.as_str(), self.reference.as_str())).chain(
            self.additional
                .iter()
                .map(|e| (e.text.as_str(), e.reference.as_str())),
        )
    }
}

impl InboxQuery {
    pub fn parse(raw: &str, all_terms: bool) -> Result<Self> {
        Self::from_flags(raw, all_terms, false)
    }

    pub fn from_flags(raw: &str, all_terms: bool, any_term: bool) -> Result<Self> {
        let mode = match (all_terms, any_term) {
            (false, false) => QueryMode::Phrase,
            (true, false) => QueryMode::All,
            (false, true) => QueryMode::Any,
            (true, true) => anyhow::bail!("all_terms and any_term cannot be combined"),
        };
        let literal = raw.trim();
        ensure!(
            !literal.is_empty()
                && literal.chars().count() <= 128
                && !literal
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')),
            "query must be a single line of 1 to 128 characters"
        );
        // Escape identifiers such as foo.bar, C++ and [ios]. Never interpret a
        // user's input as a regular expression, FTS expression or file path.
        let compile = |term: &str| {
            RegexBuilder::new(&regex::escape(term))
                .case_insensitive(true)
                .build()
        };
        let mut terms = Vec::<Term>::new();
        if mode != QueryMode::Phrase {
            for (index, word) in literal.split_whitespace().enumerate() {
                // Use the same Unicode case folding as the search itself.
                if terms.iter().any(|term| {
                    term.pattern
                        .find(word)
                        .is_some_and(|m| m.len() == word.len())
                }) {
                    continue;
                }
                terms.push(Term {
                    position: index + 1,
                    pattern: compile(word)?,
                });
            }
        } else {
            terms.push(Term {
                position: 1,
                pattern: compile(literal)?,
            });
        }
        Ok(Self {
            literal: literal.to_owned(),
            mode,
            terms,
        })
    }

    pub(super) fn term_counts(&self, items: &[StatusItem], events: &[Event]) -> Vec<TermCount> {
        let mut counts: Vec<_> = self
            .terms
            .iter()
            .map(|term| TermCount {
                position: term.position,
                ..TermCount::default()
            })
            .collect();
        count_shown(&mut counts, items, events);
        // Reserve the largest possible numerators while fitting the page.
        // The cursor hashes this complete result before the page is sliced.
        for c in &mut counts {
            c.items = c.shown_items;
            c.evidence = c.shown_evidence;
        }
        counts
    }

    pub(super) fn diagnose(&self, found: u64, most_in_item: u32) -> Option<TermDiagnosis> {
        let total = self.terms.len();
        if self.mode != QueryMode::All || total < 2 {
            return None;
        }
        let matched = found.count_ones() as usize;
        let reason = if matched == 0 {
            TermReason::NoneFound
        } else if matched < total {
            TermReason::SomeMissing
        } else if most_in_item as usize == total {
            TermReason::SplitEvidence
        } else {
            TermReason::SplitItems
        };
        let missing_positions = self
            .terms
            .iter()
            .enumerate()
            .filter_map(|(i, term)| (found & (1u64 << i) == 0).then_some(term.position))
            .collect();
        Some(TermDiagnosis {
            reason,
            total,
            matched,
            missing_positions,
        })
    }

    pub(super) fn locate(
        &self,
        event: &mut Event,
        id: &str,
        message: &str,
        span: Range<usize>,
    ) -> Option<InboxMatch> {
        let source = &message[span.clone()];
        // Match within this one span, before considering the next event.
        // An overlapping term or a repeated word can share the same position.
        // A 128-character single line fits at most 64 nonempty words.
        let mut bits = 0u64;
        let mut hits = Vec::new();
        for (i, term) in self.terms.iter().enumerate() {
            if let Some(hit) = term.pattern.find(source) {
                bits |= 1u64 << i;
                hits.push(hit.range());
            }
        }
        if hits.is_empty() {
            return None;
        }
        // The stored message is redacted. Do not expose a new slice if
        // reapplying its protection would invalidate the source coordinates.
        if event.clipped {
            if Redactor::redact_inplace(source) != source {
                return None;
            }
        } else if source != event.text {
            return None;
        }
        if self.mode == QueryMode::All && hits.len() < self.terms.len() {
            event.partial_terms = bits;
            return None;
        }
        let term_positions = if self.mode == QueryMode::Any {
            self.terms
                .iter()
                .enumerate()
                .filter_map(|(i, term)| (bits & (1u64 << i) != 0).then_some(term.position))
                .collect()
        } else {
            Vec::new()
        };
        let ranges = windows(source, hits);
        let leading = ranges[0].start > 0;
        let trailing = ranges.last()?.end < source.len();
        let mut excerpts = ranges.into_iter().map(|range| {
            let offset = message[..span.start + range.start].chars().count();
            let location = format!(
                "{} #{} @ char {offset}",
                event.origin.label(),
                event.origin.index
            );
            let reference = if location == event.location {
                event.reference.clone()
            } else {
                crate::recall::reference::seal(id, &location, message)
            };
            InboxExcerpt {
                text: source[range].to_owned(),
                reference,
            }
        });
        let InboxExcerpt { text, reference } = excerpts.next()?;
        Some(InboxMatch {
            text,
            reference,
            additional: excerpts.collect(),
            term_positions,
            leading,
            trailing,
        })
    }
}

// Keep one continuous quote whenever possible. For distant matches, divide
// the preview space between terms and never attach one reference to a splice.
fn windows(source: &str, mut hits: Vec<Range<usize>>) -> Vec<Range<usize>> {
    hits.sort_unstable_by_key(|r| (r.start, r.end));
    hits.dedup();
    let first = hits[0].start;
    let last = hits.iter().map(|r| r.end).max().unwrap();
    let length = source[first..last].chars().take(65).count();
    if length <= 64 || hits.len() == 1 {
        let spare = 64usize.saturating_sub(length);
        let after = source[last..].chars().take(spare / 2).count();
        let start = back(source, first, spare - after);
        let end = source[start..]
            .char_indices()
            .nth(64)
            .map_or(source.len(), |(i, _)| start + i);
        hits.truncate(1);
        hits[0] = start..end.max(last);
        return hits;
    }
    let used: usize = hits.iter().map(|r| source[r.clone()].chars().count()).sum();
    let pad = 64usize.saturating_sub(used + hits.len() - 1) / (2 * hits.len());
    let mut parts: Vec<Range<usize>> = Vec::new();
    for hit in hits {
        let start = back(source, hit.start, pad);
        let end = source[hit.end..]
            .char_indices()
            .nth(pad)
            .map_or(source.len(), |(i, _)| hit.end + i);
        if let Some(prev) = parts.last_mut().filter(|r| r.end >= start) {
            prev.end = prev.end.max(end);
        } else {
            parts.push(start..end);
        }
    }
    parts
}

fn back(source: &str, at: usize, count: usize) -> usize {
    source[..at]
        .char_indices()
        .rev()
        .take(count)
        .last()
        .map_or(at, |(i, _)| i)
}

#[derive(Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EmptyReason {
    Filtered,
    PartialScan,
    #[default]
    NoMatch,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TermReason {
    NoneFound,
    SomeMissing,
    SplitEvidence,
    SplitItems,
}

#[derive(Serialize)]
pub struct TermDiagnosis {
    pub reason: TermReason,
    pub total: usize,
    pub matched: usize,
    pub missing_positions: Vec<usize>,
}

impl TermDiagnosis {
    fn notice(&self) -> String {
        match self.reason {
            TermReason::NoneFound => format!(
                "可见事项中 {} 个词均未出现，可核对范围或换一种写法。",
                self.total
            ),
            TermReason::SomeMissing => {
                let positions = self
                    .missing_positions
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join("、");
                format!(
                    "可见事项中命中 {}/{} 个词。请核对输入中的第 {positions} 个词，或去掉后重查。",
                    self.matched, self.total
                )
            }
            TermReason::SplitEvidence => format!(
                "同一事项的不同证据合起来包含全部 {} 个词，可拆开查询再核对事项历史。",
                self.total
            ),
            TermReason::SplitItems => format!("{} 个词分属不同事项，可分别查询核对。", self.total),
        }
    }
}

/// Only describe an empty filtered result set, never an empty page. Do not
/// expose the query or a list of the excluded items in the diagnosis.
#[derive(Default, Serialize)]
pub struct InboxEmpty {
    pub reason: EmptyReason,
    pub matched_items: usize,
    pub excluded_by_state: usize,
    pub excluded_by_reason: usize,
    pub excluded_by_view: usize,
    pub partial: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terms: Option<TermDiagnosis>,
}

impl InboxEmpty {
    pub(super) fn finish(mut self, coverage: &super::InboxCoverage, truncated: bool) -> Self {
        self.partial = truncated
            || coverage.limited_sessions > 0
            || coverage.unavailable_marks > 0
            || coverage.more_sessions
            || coverage.checkpoint_gap == Some(true);
        self.reason = if self.matched_items > 0 {
            EmptyReason::Filtered
        } else if self.partial {
            EmptyReason::PartialScan
        } else {
            EmptyReason::NoMatch
        };
        self
    }

    pub(super) fn notice(&self, coverage: &super::InboxCoverage) -> String {
        let mut text = match self.reason {
            EmptyReason::Filtered => {
                let mut text = format!("关键词命中 {} 项，均被筛掉。", self.matched_items);
                if self.excluded_by_state > 0 {
                    text.push_str(&format!(
                        "状态排除 {} 项，可去掉 --state。",
                        self.excluded_by_state
                    ));
                }
                if self.excluded_by_reason > 0 {
                    text.push_str(&format!(
                        "变化原因排除 {} 项，可去掉 --reason 并用 --view changes 重查。",
                        self.excluded_by_reason
                    ));
                }
                if self.excluded_by_view > 0 {
                    text.push_str(&format!("当前视图排除 {} 项。", self.excluded_by_view));
                    if coverage.view == super::InboxView::Changes {
                        text.push_str("可去掉变化筛选和补查参数，用 --view all 查近期事项。");
                    } else {
                        text.push_str("可用 --view all 重查。");
                    }
                }
                text
            }
            EmptyReason::PartialScan => "已查原文未命中，扫描范围有限。".to_owned(),
            EmptyReason::NoMatch if coverage.scanned_sessions == 0 => {
                "当前范围无会话，请核对 --cwd、--since 和 --agent。".to_owned()
            }
            EmptyReason::NoMatch if self.terms.is_some() => String::new(),
            EmptyReason::NoMatch if coverage.all_terms == Some(true) => {
                "当前范围未命中，可减少关键词后重查。".to_owned()
            }
            EmptyReason::NoMatch => {
                "当前范围的事项原文未命中，可缩短关键词或换一种写法。".to_owned()
            }
        };
        if let Some(terms) = &self.terms {
            text.push_str(&terms.notice());
        }
        if self.partial && coverage.checkpoint_gap != Some(true) {
            if coverage.more_sessions
                && coverage.scanned_sessions < super::MAX_SESSIONS
                && coverage.view != super::InboxView::Changes
            {
                text.push_str("可增大 --limit（最多 64）后重查。");
            } else {
                text.push_str("可用 engram search 核对归档原文。");
            }
        }
        text
    }
}
