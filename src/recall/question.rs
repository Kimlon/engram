//! Promote a direct answer only when the named subject and the evidence
//! occur together in a winning message. This never issues a broader query.
use super::{SourceMatch, SourceRecordRow};
use crate::model::{Phase, Role};
use regex::Regex;
use std::sync::LazyLock;

enum Kind {
    Requirement,
    Purpose,
    Capability,
    Outcome,
    Status(String),
}

pub(super) struct Question {
    kind: Kind,
    subject: Regex,
    quantity: bool,
}

// Match the question tail, keeping the subject intact (including version
// numbers). Do not reinterpret a standalone keyword or a literal quotation.
static QUESTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?x)
      (?:
        (?P<purpose>是(?:做|干)什么的|有什么用(?:途)?|用来做什么)
       |(?P<capability>(?:能|可以)(?:发现|检测|识别|检查出)(?:哪些|什么)(?:问题|风险|异常)?|能做什么|(?:有|支持)哪些功能)
       |(?:最后|最终|后来|现在|目前|已经)?\s*
          (?P<action>发布|上线|部署|合并|修复|清理|删除|完成|通过)(?:了[吗没]|了没有|没有|没)
       |(?:有多少[，,\s]*)?(?:最后|后来|最终|现在|目前)?(?:怎么处理[了的]|怎么定的|的结论是什么|的状态是什么)
      )$").unwrap()
});
// Auto routing must recognize the same question with or without a final
// question mark, before the broader decision-history suffix grammar.
pub(super) fn is_direct(query: &str) -> bool {
    Question::parse(query, super::snippet::speaker_query(query)).is_some()
}

static PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:请问\s*)?(?:(?:之前|上次|当时)(?:保留|保存|留下|生成)?的|新项目|这个项目|这个工具)?",
    )
    .unwrap()
});
static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^v?[0-9]+(?:\.[0-9]+)+$").unwrap());
static RESULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:已(?:经)?(?:正式|全部|成功)?|尚未|还没|没有|未)(?:发布|上线|部署|合并|修复|清理|删除|完成|通过|移入|移至|处理|保留|恢复|撤回|撤销|回滚|取消|下架|关闭|开启)|失败|撤销|不再|最终决定|改为|改成|决定采用|确定为").unwrap()
});
static NON_ANSWER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"计划|打算|建议|准备|下一步|预计|如果|假设|假如|一旦|是否|待确认|将于|之前曾|原先|旧版|有什么要求|有哪些要求").unwrap()
});
static REQUIREMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"暂缓|暂不|先不|不要|不用|必须|要求|只做|保留|需要|禁止|优先|先做|先处理|可以|允许")
        .unwrap()
});
static PURPOSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"负责|用于|用来|专门|旨在|主要用途|主要功能|定位是|是一个|是一款|是一套").unwrap()
});
static CAPABILITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"识别|检测|检查出|支持|包括|覆盖|可以|可查|能查|列出|(?:能|可)发现").unwrap()
});
static CHECK_RESULT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:已(?:经)?|尚未|还没|未|没|没有)?(?:通过|成功|失败)了?(?:$|[。！\s])").unwrap()
});

// Check the predicate immediately following the subject. A leading comma
// can introduce the result, but a later clause may concern another object.
fn status_matches(before: &str, after: &str, action: &str) -> bool {
    let sep = ['，', ',', '、', '|'];
    let before = before.rsplit(sep).next().unwrap_or_default();
    let state = after
        .trim_start_matches(|c: char| c.is_whitespace() || "，,:：*`".contains(c))
        .split(sep)
        .next()
        .unwrap_or_default();
    if state.contains(['?', '？']) || NON_ANSWER.is_match(before) || NON_ANSWER.is_match(state) {
        return false;
    }
    if action == "通过" && CHECK_RESULT.is_match(state) {
        return true;
    }
    let Some(result) = RESULT.find(state) else {
        return false;
    };
    let tail = state[result.end()..].trim_start();
    if tail.starts_with("之后") || tail.starts_with('后') {
        return false;
    }
    let prefix = state[..result.start()].trim();
    if result.as_str() == "失败" {
        return prefix == action;
    }
    let reversal = matches!(action, "发布" | "上线" | "部署" | "合并")
        && ["撤回", "回滚", "下架", "取消", "撤销"]
            .iter()
            .any(|verb| result.as_str().ends_with(verb));
    matches!(
        prefix,
        "" | "现在" | "目前" | "最终" | "现" | "仍" | "还" | "已确认"
    ) && (result.as_str().ends_with(action) || reversal)
}

impl Question {
    pub(super) fn parse(query: &str, speaker: Option<(Role, &str)>) -> Option<Self> {
        let q = query.trim().trim_end_matches(['？', '?', '。']);
        let (kind, subject) = if let Some((role, topic)) = speaker {
            if role != Role::Prompt || !(q.ends_with("有什么要求") || q.ends_with("有哪些要求"))
            {
                return None;
            }
            (
                Kind::Requirement,
                topic.strip_suffix("支持").unwrap_or(topic),
            )
        } else {
            let m = QUESTION.captures(q)?;
            let kind = if let Some(action) = m.name("action") {
                Kind::Status(action.as_str().to_owned())
            } else if m.name("purpose").is_some() {
                Kind::Purpose
            } else if m.name("capability").is_some() {
                Kind::Capability
            } else {
                Kind::Outcome
            };
            (kind, &q[..m.get(0)?.start()])
        };
        let subject = PREFIX.replace(subject.trim(), "");
        let subject = subject.trim();
        if !(2..=80).contains(&subject.chars().count()) {
            return None;
        }
        // A Chinese possessive between a named target and its check can
        // be omitted in the answer. Never drop the check or qualifiers.
        let check = if matches!(&kind, Kind::Status(action) if action == "通过") {
            ["构建", "编译", "测试", "检查", "验证", "验收", "回归"]
                .into_iter()
                .find_map(|suffix| {
                    let part = subject.strip_suffix(suffix)?.trim_end();
                    let name = part.strip_suffix('的').unwrap_or(part).trim_end();
                    (!name.is_empty()).then_some((name, suffix))
                })
        } else {
            None
        };
        let name = check.map_or(subject, |(name, _)| name);
        let mut pattern = name
            .split_whitespace()
            .map(|part| {
                if VERSION.is_match(part) {
                    format!("v?{}", regex::escape(part.trim_start_matches(['V', 'v'])))
                } else {
                    regex::escape(part)
                }
            })
            .collect::<Vec<_>>()
            .join(r"[ \t]*");
        if let Some((_, suffix)) = check {
            pattern.push_str(r"[ \t]*的?[ \t]*");
            pattern.push_str(suffix);
        }
        Some(Self {
            kind,
            subject: Regex::new(&format!("(?i){pattern}")).ok()?,
            quantity: q.contains("多少"),
        })
    }

    fn strength(&self, before: &str, after: &str) -> Option<u8> {
        let clause = format!("{before} {after}");
        let direct = match &self.kind {
            Kind::Status(action) => status_matches(before, after, action),
            _ if clause.contains(['?', '？']) || NON_ANSWER.is_match(&clause) => false,
            Kind::Requirement => {
                REQUIREMENT.is_match(&clause) || crate::extract::USER_CHANGE.is_match(&clause)
            }
            Kind::Purpose => PURPOSE.is_match(after),
            Kind::Capability => CAPABILITY.is_match(after),
            Kind::Outcome => RESULT.is_match(&clause),
        };
        direct
            .then_some(1 + u8::from(self.quantity && clause.contains(|c: char| c.is_ascii_digit())))
    }

    pub(super) fn role(&self) -> Role {
        if matches!(self.kind, Kind::Requirement) {
            Role::Prompt
        } else {
            Role::Assistant
        }
    }

    pub(super) fn best(&self, rec: &SourceRecordRow) -> Option<Evidence> {
        let role = self.role();
        let messages = if role == Role::Prompt {
            &rec.prompts
        } else {
            &rec.asst
        };
        let mut best = None;
        for turn in rec
            .timeline
            .iter()
            .filter(|t| t.role == role && t.phase != Phase::Commentary)
        {
            let Some(text) = messages.get(turn.index) else {
                continue;
            };
            if text.starts_with("[external_agent_tool_") {
                continue;
            }
            for m in self.subject.find_iter(text) {
                let left = &text[..m.start()];
                let right = &text[m.end()..];
                let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
                if (m.as_str().starts_with(ident) && left.ends_with(ident))
                    || (m.as_str().starts_with(|c: char| c.is_ascii_digit())
                        && left
                            .strip_suffix('.')
                            .is_some_and(|s| s.ends_with(|c: char| c.is_ascii_digit())))
                    || (m.as_str().ends_with(ident) && right.starts_with(ident))
                    || (m.as_str().ends_with(|c: char| c.is_ascii_digit())
                        && (right.starts_with('-')
                            || right
                                .strip_prefix('.')
                                .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))))
                {
                    continue;
                }
                let boundary = ['。', '！', '；', '\n', ';'];
                // Bound the work per occurrence even in a long, unbroken log line.
                let left = &left[left.char_indices().rev().nth(31).map_or(0, |(p, _)| p)..];
                let right = &right[..right.char_indices().nth(48).map_or(right.len(), |(p, _)| p)];
                let before = left.rsplit(boundary).next().unwrap_or_default();
                let after = right.split(boundary).next().unwrap_or_default();
                let Some(strength) = self.strength(before, after) else {
                    continue;
                };
                // A newly appended unrelated message must not refresh an old
                // decision. Tie-break within one turn using the later occurrence.
                let score = (turn.ts.map(|t| (t * 1000.0) as i64), strength);
                if best.as_ref().is_none_or(|e: &Evidence| score >= e.score) {
                    best = Some(Evidence {
                        score,
                        role,
                        index: turn.index,
                        byte: m.start(),
                        length: m.as_str().chars().count(),
                    });
                }
            }
        }
        best
    }
}

pub(super) struct Evidence {
    pub score: (Option<i64>, u8),
    role: Role,
    index: usize,
    byte: usize,
    length: usize,
}

impl Evidence {
    pub(super) fn resolve<'a>(&self, rec: &'a SourceRecordRow) -> Option<SourceMatch<'a>> {
        let text = match self.role {
            Role::Prompt => &rec.prompts,
            Role::Assistant => &rec.asst,
        }
        .get(self.index)?;
        Some(SourceMatch {
            role: self.role.label(),
            index: self.index,
            start: text.get(..self.byte)?.chars().count(),
            length: self.length,
            text,
        })
    }
}
