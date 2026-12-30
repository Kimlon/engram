//! Build a conservative history from explicit subject matches. Never feed
//! rendered text (or a budget-trimmed set of turns) back into classification.
use super::{DecisionReport, Event, Kind, Topic, UNCERTAIN};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::LazyLock};

const NOTICE: &str = "仅据历史记录归纳，未核对当前状态。实施声明不代表验证通过。\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    Pending,
    Changed,
    ReportedDone,
    Verified,
    Uncertain,
    Decided,
}

impl std::str::FromStr for DecisionStatus {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        Self::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(s))
            .map_err(|_| anyhow::anyhow!("invalid state, expected pending, changed, reported_done, uncertain, verified or decided"))
    }
}

impl DecisionStatus {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Pending => "待处理或待验证",
            Self::Changed => "用户已更正",
            Self::ReportedDone => "已报告实施，验证待核实",
            Self::Verified => "有验证通过记录",
            Self::Uncertain => "状态不确定",
            Self::Decided => "已有决定",
        }
    }
}

#[derive(Serialize)]
pub struct StatusItem {
    pub status: DecisionStatus,
    /// Zero-based positions in the same report's chronological event list.
    pub evidence: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_stats: Option<super::EvidenceStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matching_evidence: Option<usize>,
    #[serde(skip)]
    pub(super) duplicate_preview: bool,
    #[serde(flatten)]
    pub inbox: Option<super::InboxUpdate>,
}

// Remove reporting verbs, never the object of the check. In particular,
// "simulator" and "device", versions and different filenames stay distinct.
// No fuzzy match on a common project name or on a single generic verb.
pub(super) fn subject(text: &str) -> String {
    static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)^(?:
            [\s，,：:*\#\-•]+|我(?:们)?(?:刚刚|刚才|刚|已经|已)\s*(?:把|将)|撤回之前的决定|取消之前的决定|最终决定|决定采用|更正|改一下|请把|请将|把|将|
            已(?:经)?(?:实现|完成|提交|合并|发布|安装|部署|更新|修复|修改|验证|通过|添加|推送)|
            (?:we\s+)?(?:have\s+)?(?:implemented|fixed|updated|verified|completed|shipped)\s+
        )+").unwrap()
    });
    static END: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)
            (?:改为|改成|改回|更改为|换成|改用|默认(?:开启|关闭|启用|禁用|打开|为)|采用|决定使用).*$
            | (?:(?:尚未|仍未|未能|还未|还没|已经|已|尚待|仍需|还需|没有|暂未|待|未|没|无法|不|全部|均|通过了|成功|完成|通过|失败|没过|
                验证|测试|检查|回归|验收|确认|了|的|\s)
              | (?:已(?:经)?|尚未|未|没|还未|待)(?:执行|运行|实现|修复|更新|部署|提交|合并|发布|修改|解决|安装|推送)
              | \b(?:is|has|have|was|were|been|not|yet|still|pending|unverified|verified|verification|tested|tests?|checks?|passed|failed|succeeded|implemented|fixed|completed|shipped)\b
            )+[\s。.!！,，;；:*]*$
        ").unwrap()
    });
    let folded = text
        .trim_end_matches(['。', '.', '!', '！', '，', ',', ';', '；'])
        .to_lowercase();
    let rest = PREFIX.replace(&folded, "");
    let topic = END.replace(&rest, "");
    topic.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn preference(text: &str) -> Option<bool> {
    let on = text.contains("默认开启") || text.contains("默认启用");
    let off = text.contains("默认关闭") || text.contains("默认禁用");
    (on != off).then_some(on)
}

fn state(events: &[Event], indices: &[usize]) -> DecisionStatus {
    use DecisionStatus::*;
    let mut previous: Option<&Event> = None;
    let mut setting = None;
    let mut status = Uncertain;
    for &index in indices {
        let event = &events[index];
        if !event.ordered || event.origin.ts.is_none() || event.clipped {
            return Uncertain;
        }
        if let Some(last) = previous {
            if last.session_id != event.session_id && last.origin.ts == event.origin.ts {
                return Uncertain;
            }
            if last.session_id == event.session_id
                && last.origin == event.origin
                && matches!(
                    (last.kind, event.kind),
                    (Kind::Verification, Kind::Pending) | (Kind::Pending, Kind::Verification)
                )
            {
                return Uncertain;
            }
        }
        let value = preference(&event.text);
        if event.kind == Kind::UserUpdate {
            setting = value;
        } else if let Some(v) = value {
            if setting.is_some_and(|prior| prior != v) {
                return Uncertain;
            }
            setting = Some(v);
        }
        status = match event.kind {
            Kind::Pending => Pending,
            Kind::UserUpdate => Changed,
            Kind::Implementation => ReportedDone,
            Kind::Verification => Verified,
            // A design choice alone cannot settle an outstanding check or
            // provide implementation evidence for a user's correction.
            Kind::Decision if matches!(status, Changed | Pending | ReportedDone) => status,
            Kind::Decision => Decided,
            Kind::Request | Kind::Artifact => unreachable!("not a status event"),
        };
        previous = Some(event);
    }
    status
}

impl DecisionReport {
    pub(super) fn status_intro(&self) -> String {
        let mut body = self.snapshot.notice();
        body.push_str(if self.page.is_some() && self.next_cursor.is_some() {
            "历史归纳，现状未核实。实施不代表验证通过。\n"
        } else {
            NOTICE
        });
        if let Some(coverage) = &self.coverage {
            body.push_str(&coverage.notice(self.summary.is_some()));
        }
        if let Some(summary) = self
            .summary
            .as_ref()
            .filter(|_| self.coverage.as_ref().is_none_or(|c| c.empty.is_none()))
        {
            body.push_str(&summary.notice());
        }
        if self.uncertain_order {
            body.push_str(UNCERTAIN);
        }
        body
    }

    pub(super) fn item_heading(&self, item: &StatusItem) -> String {
        let mut out = format!("\n## {}", item.status.label());
        if let Some(info) = &item.inbox {
            info.append_details(&mut out);
        }
        out.push('\n');
        if let Some(stats) = &item.evidence_stats {
            out.push_str(&stats.line(self.detail.is_some()));
        }
        if self
            .coverage
            .as_ref()
            .is_some_and(|c| c.multiple_directories)
        {
            out.push_str(&self.events[item.evidence[0]].cwd);
            out.push('\n');
        }
        if let Some(info) = &item.inbox {
            if let Some(count) = item.matching_evidence {
                out.push_str(&format!("命中 {count} 条 · "));
            }
            if self.summary.is_some()
                || item.matching_evidence.is_some()
                || self.detail.is_some()
                || self
                    .coverage
                    .as_ref()
                    .is_some_and(|c| c.show_ids == Some(true))
            {
                out.push_str(&format!("--item {}\n", info.item_id));
            }
        }
        out
    }

    pub(super) fn item_text(&self, item: &StatusItem) -> String {
        if let Some(preview) = &item.preview {
            let info = item.inbox.as_ref().unwrap();
            let count = item.evidence_stats.as_ref().unwrap().total;
            let mut out = format!("- {}", item.status.label());
            info.append_details(&mut out);
            if let Some(hits) = item.matching_evidence {
                out.push_str(&format!(" · 命中 {hits}/{count} 条"));
            } else {
                out.push_str(&format!(" · {count} 条"));
            }
            out.push_str(&format!(" · {preview}\n"));
            let event = &self.events[item.evidence[0]];
            if self
                .coverage
                .as_ref()
                .is_some_and(|c| c.multiple_directories)
            {
                out.push_str(&format!("  {}\n", event.cwd));
            }
            if item.duplicate_preview {
                out.push_str(&format!("  {} · {}\n", event.session_id, event.location));
            }
            out.push_str(&format!("  --item {}\n", info.item_id));
            return out;
        }
        let mut out = self.item_heading(item);
        let mut prior = None;
        for &i in &item.evidence {
            let e = &self.events[i];
            if prior != Some(&e.session_id) {
                out.push_str(&e.session_id);
                out.push('\n');
                prior = Some(&e.session_id);
            }
            out.push_str(&e.line());
        }
        out
    }

    pub(super) fn render_status(&self, items: &[StatusItem], budget: usize) -> String {
        let mut out = self.status_intro();
        if let Some(detail) = &self.detail {
            out.push_str(&detail.notice());
        }
        if self.truncated {
            out.push_str(&self.page_notice());
        } else if items.is_empty() {
            match &self.coverage {
                Some(c) if c.empty.is_some() => (),
                Some(_) => out.push_str("上述范围内未找到匹配事项，仍可按主题查阅原文。\n"),
                None => out.push_str("未找到可判断状态的事项。可查看完整的决策时间线。\n"),
            }
        }
        for item in items {
            out.push_str(&self.item_text(item));
        }
        if let Some(summary) = &self.summary {
            summary.explain(&mut out, budget);
        }
        self.finish_render(out, budget)
    }

    pub(super) fn prepare_status(&mut self, topic: Option<&Topic>) {
        let mut groups = HashMap::<(&str, String), Vec<usize>>::new();
        let mut last_topic = HashMap::new();
        for (i, event) in self.events.iter().enumerate() {
            let mut key = if topic.is_none() {
                super::inbox::subject(&event.text)
            } else {
                subject(&event.text)
            };
            if let Some(topic) = topic {
                if let Some(rest) = key
                    .strip_prefix(&topic.raw)
                    .and_then(|s| s.trim_start().strip_prefix('的'))
                {
                    key = format!("{} {}", topic.raw, rest.trim_start());
                }
                if !topic.matches(&event.text) {
                    if event.kind == Kind::UserUpdate {
                        // A short correction can only inherit an explicit decision
                        // from this session, never a neighboring session by date.
                        if let Some(previous) = last_topic.get(&event.session_id) {
                            key = String::clone(previous);
                        }
                    } else if !key.is_empty() {
                        key = format!("{} {key}", topic.raw);
                    }
                }
            } else if super::inbox::ambiguous(&key) {
                // Without a topic, a generic "device" or "it" must never
                // carry a success from one exchange to another.
                key.clear();
            }
            if key.is_empty() || event.clipped {
                key = format!("\0{}", event.reference);
            }
            if topic.is_some() && matches!(event.kind, Kind::Decision | Kind::UserUpdate) {
                last_topic.insert(&event.session_id, key.clone());
            }
            groups.entry((&event.cwd, key)).or_default().push(i);
        }

        let mut items = groups
            .into_iter()
            .map(|((cwd, key), evidence)| StatusItem {
                evidence_stats: None,
                preview: None,
                matching_evidence: None,
                duplicate_preview: false,
                inbox: topic
                    .is_none()
                    .then(|| super::InboxUpdate::identify(cwd, &key, self, &evidence)),
                status: if self.truncated {
                    DecisionStatus::Uncertain
                } else {
                    state(&self.events, &evidence)
                },
                evidence,
            })
            .collect::<Vec<_>>();
        // Whole items only. Omitting a later failure or correction from an
        // otherwise visible chain would give a false impression of success.
        items.sort_by_key(|item| {
            let open = matches!(
                item.status,
                DecisionStatus::Pending | DecisionStatus::Changed | DecisionStatus::Uncertain
            );
            std::cmp::Reverse((open, item.evidence.last().copied()))
        });
        self.items = Some(items);
    }

    pub(super) fn retain_items(&mut self, mut keep: impl FnMut(&StatusItem, &[Event]) -> bool) {
        let items = self.items.as_mut().unwrap();
        items.retain(|item| keep(item, &self.events));
        let mut keep = vec![false; self.events.len()];
        for &i in items.iter().flat_map(|item| &item.evidence) {
            keep[i] = true;
        }
        let mut flags = keep.iter().copied();
        self.events.retain(|_| flags.next().unwrap());
        let mut next = 0;
        let positions = keep
            .into_iter()
            .map(|keep| {
                let pos = next;
                next += usize::from(keep);
                pos
            })
            .collect::<Vec<_>>();
        for index in items.iter_mut().flat_map(|item| &mut item.evidence) {
            *index = positions[*index];
        }
    }
}
