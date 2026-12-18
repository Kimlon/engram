//! Count only the evidence that determined this item's history, before
//! sampling or paging. Checkpoint time and reminder deadlines aren't events.
use super::super::{Event, Kind, ZERO_FAILURES};
use super::{DecisionReport, InboxCoverage};
use chrono::{Local, TimeZone};
use regex::Regex;
use serde::Serialize;
use std::collections::HashSet;
use std::sync::LazyLock;

#[derive(Serialize, Default)]
pub struct EvidenceStats {
    pub total: usize,
    pub omitted: usize,
    pub sessions: usize,
    pub first_ts: Option<f64>,
    pub last_ts: Option<f64>,
    pub unknown_time: usize,
    pub backfilled: usize,
    pub repeat_failures: usize,
}

fn explicit_failure(text: &str) -> bool {
    // Pending also covers untested work and requests to check something.
    static FAILED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)
            (?:测试|构建|验证|编译|验收|回归|用例|检查)(?:仍然|再次|仍|又|已经|结果|全部|最终|均|都|\s|[:：]){0,6}(?:失败|没过|不通过|不成功|未成功|没有成功)
            | \b(?:failed|failing|did(?:n't|\s+not)\s+pass)\b").unwrap()
    });
    FAILED.is_match(&ZERO_FAILURES.replace_all(text, ""))
}

impl EvidenceStats {
    pub(super) fn from_evidence(events: &[Event], evidence: &[usize]) -> Self {
        // Most compact rows have a single quote. They cannot contain a
        // repeat or a backfill relative to an earlier observation.
        if let &[only] = evidence {
            let ts = events[only].origin.ts;
            return Self {
                total: 1,
                sessions: 1,
                first_ts: ts,
                last_ts: ts,
                unknown_time: usize::from(ts.is_none()),
                ..Self::default()
            };
        }
        let mut stats = Self {
            total: evidence.len(),
            ..Self::default()
        };
        let mut sessions = HashSet::new();
        let mut first_failure = None;
        // Events are chronological, followed by undated evidence. Backfills
        // are identifiable only relative to a dated, already known quote.
        let previous = evidence.iter().rev().find_map(|&i| {
            let event = &events[i];
            event
                .origin
                .ts
                .filter(|_| event.since_checkpoint == Some(false))
        });
        for &i in evidence {
            let event = &events[i];
            sessions.insert(&event.session_id);
            let Some(ts) = event.origin.ts else {
                stats.unknown_time += 1;
                continue;
            };
            stats.first_ts.get_or_insert(ts);
            stats.last_ts = Some(ts);
            if event.since_checkpoint == Some(true) && previous.is_some_and(|t| ts < t) {
                stats.backfilled += 1;
            }
            if event.kind == Kind::Pending
                && !event.clipped
                && explicit_failure(&event.text)
                && ts > *first_failure.get_or_insert(ts)
            {
                stats.repeat_failures += 1;
            }
        }
        stats.sessions = sessions.len();
        stats
    }

    pub(in crate::recall::decisions) fn line(&self, detail: bool) -> String {
        let mut out = format!("证据 {} 条", self.total);
        if self.omitted > 0 && !detail {
            out.push_str(&format!("，另有 {} 条未展开", self.omitted));
        }
        if self.sessions > 1 {
            out.push_str(&format!(" · {} 个会话", self.sessions));
        }
        // A single dated citation already has its time on the next line.
        if self.total > 1 {
            let local = |ts: f64| Local.timestamp_opt(ts as i64, 0).single();
            if let (Some(first), Some(last)) =
                (self.first_ts.and_then(local), self.last_ts.and_then(local))
            {
                out.push_str(&format!(
                    " · 已知时间 {}",
                    first.format("%Y-%m-%d %H:%M:%S")
                ));
                if first != last {
                    out.push_str(&format!(" 至 {}", last.format("%Y-%m-%d %H:%M:%S")));
                }
            }
        }
        if self.unknown_time > 0 {
            out.push_str(&format!(" · {} 条时间未知", self.unknown_time));
        }
        if self.backfilled > 0 {
            out.push_str(&format!(" · 历史补录 {} 条", self.backfilled));
        }
        if self.repeat_failures > 0 {
            out.push_str(&format!(" · 历史中再次失败 {} 条", self.repeat_failures));
        }
        out.push('\n');
        out
    }
}

#[derive(Serialize)]
pub struct ItemDetail {
    pub offset: usize,
    pub shown: usize,
    pub remaining: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_match_cursor: Option<String>,
}

impl ItemDetail {
    fn progress(first: usize, last: usize, remaining: usize) -> String {
        format!("事项历史 · 状态依据整组证据。第 {first}–{last} 条，后续 {remaining} 条。\n")
    }

    pub(in crate::recall::decisions) fn notice(&self) -> String {
        if self.shown == 0 {
            return String::new();
        }
        let mut text = Self::progress(self.offset + 1, self.offset + self.shown, self.remaining);
        if let Some(cursor) = &self.next_match_cursor {
            text.push_str(&Self::jump(cursor));
        }
        text
    }

    pub(in crate::recall::decisions) fn jump(cursor: &str) -> String {
        format!("跳到后续命中 --cursor {cursor}\n")
    }

    pub(in crate::recall::decisions) fn longest_notice(total: usize) -> String {
        Self::progress(total, total, total)
    }
}

impl DecisionReport {
    // The full revision has already been matched and all unrelated quotes removed.
    pub(super) fn prepare_detail(&mut self, coverage: &mut InboxCoverage) {
        self.check_order();
        let item = &mut self.items.as_mut().unwrap()[0];
        let info = item.inbox.as_ref().unwrap();
        coverage.marked_items = usize::from(info.personal.is_some());
        coverage.hidden_items = usize::from(info.hidden);
        coverage.review_items = usize::from(info.needs_review);
        let stats = EvidenceStats::from_evidence(&self.events, &item.evidence);
        self.detail = Some(ItemDetail {
            offset: 0,
            shown: stats.total,
            remaining: 0,
            next_match_cursor: None,
        });
        item.evidence_stats = Some(stats);
    }
}

#[cfg(test)]
mod tests {
    use super::explicit_failure;

    #[test]
    fn a_missing_test_or_zero_failures_is_not_a_failed_run() {
        for line in [
            "验证尚未通过",
            "测试没有失败",
            "测试通过，0 个失败",
            "0 failed, still pending",
            "not yet tested",
        ] {
            assert!(!explicit_failure(line), "{line}");
        }
        for line in [
            "联调验证失败",
            "构建再次失败",
            "测试仍然不通过",
            "3 tests failed",
            "checks didn't pass",
        ] {
            assert!(explicit_failure(line), "{line}");
        }
    }
}
