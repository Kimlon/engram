//! One project-scoped request. The selected route is visible and never widens
//! the project or relaxes a phrase after an empty result.
use super::{
    context::brief_with_memories, decision_page, enforce_token_budget, filtered_inbox_page,
    inbox_defaults, search, InboxFilter, InboxQuery, IndexSnapshot, SearchMode, SearchOptions,
};
use crate::builder::{format_ymd, KbReadLock};
use crate::config::Config;
use crate::extract::est_tokens;
use crate::model::Role;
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
    role: Option<Role>,
    phrase: Option<InboxQuery>,
    budget: usize,
}

fn route(query: &str) -> (Intent, String) {
    let lower = query.to_lowercase();
    if lower.is_empty() {
        return (Intent::Resume, String::new());
    }
    // "你上次说待办…" asks for the speaker's words, not a list of tasks.
    if query.contains(['我', '你']) && super::snippet::speaker_query(query).is_some() {
        return (Intent::Search, query.to_owned());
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
        Self::new_with_role(cfg, cwd, query, intent, None, budget)
    }

    pub fn new_with_role(
        cfg: &Config,
        cwd: &str,
        query: &str,
        intent: Intent,
        role: Option<Role>,
        budget: Option<usize>,
    ) -> Result<Self> {
        let cwd = crate::memory::scope(cfg, cwd)?;
        ensure!(query.chars().count() <= 512, "query exceeds 512 characters");
        let query = query.trim();
        let (intent, topic) = if role.is_some() {
            ensure!(
                matches!(intent, Intent::Auto | Intent::Search),
                "role requires auto or search intent"
            );
            (Intent::Search, query.to_owned())
        } else if intent == Intent::Auto {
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
            role,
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
            Intent::Search => ("", 1),
            Intent::Auto => unreachable!(),
        };
        let opts = SearchOptions {
            cwd: Some(self.cwd),
            query: self.topic,
            role: self.role,
            limit,
            ..Default::default()
        };
        let budget = self.budget.saturating_sub(est_tokens(header));
        let body = if budget == 0 {
            String::new()
        } else {
            match self.intent {
                Intent::Auto => unreachable!(),
                Intent::Memory | Intent::Resume => {
                    let cwd = opts.cwd.as_deref().unwrap();
                    let records = crate::memory::list(cfg, root, cwd)?;
                    if self.intent == Intent::Memory {
                        super::memories::confirmed(&records, cwd, &opts.query, budget, false)
                    } else {
                        let memory = if budget >= 360 {
                            super::memories::confirmed(&records, cwd, &opts.query, budget / 3, true)
                        } else {
                            String::new()
                        };
                        let left = budget.saturating_sub(est_tokens(&memory));
                        // Use the same inspection even when the budget skips
                        // the memory section. A brief can quote the same rule.
                        memory
                            + &brief_with_memories(cfg, root, &opts, left, Some(&records))?
                                .render(left)
                    }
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
                Intent::Search => search_preview(cfg, root, &opts, budget)?,
            }
        };
        Ok(Answer {
            intent: self.intent,
            text: enforce_token_budget(&format!("{header}{body}"), self.budget),
        })
    }
}

/// One evidence item, with continuation only when another hit exists.
/// Keep the same scope and ordering as an explicit multi-hit search.
pub fn search_preview(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
) -> Result<String> {
    let mut text = String::from("历史检索 · search\n");
    text.push_str(&IndexSnapshot::read(cfg, root)?.notice());
    let page = search(cfg, root, opts, SearchMode::Preview)?;
    let Some(hit) = page.hits.first() else {
        text.push_str(if opts.offset > 0 {
            "本页未命中。\n"
        } else if opts.cwd.is_some() {
            "当前项目未命中。\n"
        } else {
            "未命中。\n"
        });
        if opts.offset == 0 {
            text.push_str(&page.empty_hint);
        }
        return Ok(enforce_token_budget(&text, budget));
    };
    if hit.cwd.is_empty() && hit.original_cwd.is_some() {
        text.push_str("通用对话（手动指定）\n");
    } else if !hit.cwd.is_empty() && (opts.cwd.is_none() || hit.original_cwd.is_some()) {
        let note = if hit.original_cwd.is_some() {
            "（手动指定）"
        } else {
            ""
        };
        text.push_str(&format!("cwd: {}{note}\n", hit.cwd));
    }
    if page.has_more {
        let next = opts.offset + 1;
        let role = opts.role.map(Role::label);
        let cli_role = role.map(|r| format!(" --role {r}")).unwrap_or_default();
        if next <= 500 {
            let mcp_role = role.map(|r| format!(", role={r}")).unwrap_or_default();
            text.push_str(&format!("更多：同条件 engram_search offset={next}, limit=4{mcp_role}（CLI --offset {next} --limit 4{cli_role}）\n"));
        } else {
            text.push_str(&format!(
                "更多：同条件 engram search --offset {next} --limit 4{cli_role}\n"
            ));
        }
    }
    if hit.also_in_other_role {
        text.push_str("用户和助手均提到该原文。\n");
    }
    let reference = hit.reference.as_deref().unwrap_or("无精确引用");
    let quote = if hit.snippet.is_empty() {
        &hit.title
    } else {
        &hit.snippet
    };
    text.push_str(&format!(
        "{} · {} · {}\n{quote}\n",
        format_ymd(hit.end),
        hit.canonical_id,
        reference
    ));
    Ok(enforce_token_budget(&text, budget))
}
