//! One project-scoped request. The selected route is visible and never widens
//! the project or relaxes a phrase after an empty result.
use super::{
    decision_page, enforce_token_budget, filtered_inbox_page, inbox_defaults, project_brief,
    run_search, InboxFilter, InboxQuery, IndexSnapshot, SearchOptions,
};
use crate::builder::{format_ymd, KbReadLock};
use crate::config::Config;
use crate::extract::{budget_prefix, est_tokens};
use anyhow::{ensure, Result};
use serde::Serialize;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Intent {
    Auto,
    Resume,
    Decisions,
    Inbox,
    Search,
    Memory,
}

#[derive(Serialize)]
pub struct Answer {
    pub intent: Intent,
    pub text: String,
}

pub struct Request {
    intent: Intent,
    cwd: String,
    topic: String,
    phrase: Option<InboxQuery>,
    budget: usize,
}

fn route(query: &str) -> (Intent, String) {
    let lower = query.to_lowercase();
    if lower.is_empty() {
        return (Intent::Resume, String::new());
    }
    if lower == "memory" {
        return (Intent::Memory, String::new());
    }
    for (intent, phrases) in [
        (
            Intent::Memory,
            &[
                "我之前有什么要求",
                "我之前有哪些要求",
                "我有什么偏好",
                "我的偏好",
                "之前有什么要求",
                "长期记忆",
                "我的要求",
                "项目约定",
                "我的习惯",
                "my preferences",
                "project rules",
                "my saved memories",
            ][..],
        ),
        (
            Intent::Inbox,
            &[
                "还有什么没做",
                "还有哪些没做",
                "还有什么没完成",
                "还有哪些待办",
                "还剩哪些待办",
                "有哪些待办",
                "待办事项",
                "待验证事项",
                "待办",
                "未完成事项",
                "what is left",
                "what's left",
                "open tasks",
                "todos",
                "todo",
            ][..],
        ),
        (
            Intent::Decisions,
            &[
                "当时为什么决定",
                "之前为什么",
                "当时为什么",
                "为什么选择",
                "为什么采用",
                "为什么",
                "之前怎么决定",
                "当时怎么定",
                "决策记录",
                "决策",
                "why did we",
                "why was",
                "why",
                "decisions about",
                "decision",
            ][..],
        ),
        (
            Intent::Resume,
            &[
                "继续上次的工作",
                "继续上次工作",
                "接着上次的工作",
                "接着上次",
                "继续上次",
                "接续项目",
                "上次做到哪了",
                "继续这个项目",
                "继续",
                "上次进展",
                "项目进展",
                "resume work",
                "resume",
                "continue",
            ][..],
        ),
    ] {
        for phrase in phrases {
            let Some((start, _)) = lower.match_indices(phrase).find(|(i, _)| {
                if !phrase.is_ascii() {
                    return true;
                }
                let word = |c: char| c.is_alphanumeric() || c == '_';
                !lower[..*i].ends_with(word) && !lower[*i + phrase.len()..].starts_with(word)
            }) else {
                continue;
            };
            let topic = format!("{} {}", &lower[..start], &lower[start + phrase.len()..]);
            let topic =
                topic.trim_matches(|c: char| c.is_whitespace() || "，。？：！,:?!".contains(c));
            return (intent, topic.to_owned());
        }
    }
    // Reuse the decision engine's history-question grammar. Keep the full
    // question for ranking; it separates the topic from the requested evidence.
    if super::decisions::subject(query) != query {
        return (Intent::Decisions, query.to_owned());
    }
    (Intent::Search, query.to_owned())
}

impl Request {
    pub fn new(
        cfg: &Config,
        cwd: &str,
        query: &str,
        intent: Intent,
        budget: Option<usize>,
    ) -> Result<Self> {
        let cwd = crate::memory::scope(cfg, cwd)?;
        ensure!(query.chars().count() <= 512, "query exceeds 512 characters");
        let query = query.trim();
        let (intent, topic) = if intent == Intent::Auto {
            route(query)
        } else {
            (intent, query.to_string())
        };
        ensure!(
            !matches!(intent, Intent::Search | Intent::Decisions) || !topic.is_empty(),
            "a search or decision topic is required"
        );
        let budget = budget.unwrap_or(if intent == Intent::Decisions {
            super::decision_defaults(false).1
        } else {
            1200
        });
        ensure!(budget > 0, "max_tokens must be positive");
        let phrase = if intent == Intent::Inbox && !topic.is_empty() {
            Some(InboxQuery::from_flags(&topic, false, false)?)
        } else {
            None
        };
        Ok(Self {
            intent,
            cwd,
            topic,
            phrase,
            budget,
        })
    }

    pub fn run(self, cfg: &Config, root: &Path) -> Result<Answer> {
        let _lock = KbReadLock::acquire(root)?;
        let (header, limit) = match self.intent {
            Intent::Resume => ("项目接续 · context --brief\n", 4),
            Intent::Decisions => ("历史决策 · decisions\n", 6),
            Intent::Inbox => ("项目待办 · inbox --summary\n", inbox_defaults(false).0),
            Intent::Memory => ("长期记忆 · memory list\n", 0),
            Intent::Search => ("历史检索 · search\n", 5),
            Intent::Auto => unreachable!(),
        };
        let opts = SearchOptions {
            cwd: Some(self.cwd),
            query: self.topic,
            limit,
            ..Default::default()
        };
        let budget = self.budget.saturating_sub(est_tokens(header));
        let body = if budget == 0 {
            String::new()
        } else {
            match self.intent {
                Intent::Auto => unreachable!(),
                Intent::Memory => super::memories::confirmed(
                    cfg,
                    root,
                    opts.cwd.as_deref().unwrap(),
                    &opts.query,
                    budget,
                    false,
                )?,
                Intent::Resume => {
                    let memory = if budget >= 360 {
                        super::memories::confirmed(
                            cfg,
                            root,
                            opts.cwd.as_deref().unwrap(),
                            &opts.query,
                            budget / 3,
                            true,
                        )?
                    } else {
                        String::new()
                    };
                    let left = budget.saturating_sub(est_tokens(&memory));
                    memory + &project_brief(cfg, root, &opts, left)?.render(left)
                }
                Intent::Decisions => {
                    decision_page(cfg, root, &opts, budget, false, None)?.render(budget)
                }
                Intent::Inbox => {
                    let filter = InboxFilter::new(None, None, None, false)?
                        .with_summary(true)
                        .with_query(self.phrase);
                    let opts = SearchOptions {
                        query: String::new(),
                        ..opts
                    };
                    filtered_inbox_page(cfg, root, &opts, budget, filter, None)?.render(budget)
                }
                Intent::Search => {
                    let mut body = IndexSnapshot::read(cfg, root)?.notice();
                    let (hits, _, _) = run_search(cfg, root, &opts)?;
                    if hits.is_empty() {
                        body.push_str("当前项目未命中。\n")
                    }
                    for h in hits {
                        let reference = h.reference.as_deref().unwrap_or("无精确引用");
                        let label = format!(
                            "{} · {} · {}\n",
                            format_ymd(h.end),
                            h.canonical_id,
                            reference
                        );
                        let snippet = if h.snippet.is_empty() {
                            &h.title
                        } else {
                            &h.snippet
                        };
                        let remaining =
                            budget.saturating_sub(est_tokens(&body) + est_tokens(&label) + 3);
                        if remaining < 8 {
                            if est_tokens(&body) + 8 <= budget {
                                body.push_str("其余略。\n")
                            }
                            break;
                        }
                        let quote = budget_prefix(snippet, remaining.min(220));
                        body.push_str(&label);
                        body.push_str(quote);
                        if quote.len() < snippet.len() {
                            body.push('…')
                        }
                        body.push('\n');
                    }
                    body
                }
            }
        };
        Ok(Answer {
            intent: self.intent,
            text: enforce_token_budget(&format!("{header}{body}"), self.budget),
        })
    }
}
