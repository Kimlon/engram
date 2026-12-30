//! One project-scoped request. The selected route is visible and never widens
//! the project or relaxes a phrase after an empty result.
use super::{
    context::brief_with_memories, decision_page, enforce_token_budget, filtered_inbox_page,
    inbox_defaults, search_and_check, InboxFilter, InboxQuery, SearchMode, SearchOptions,
};
use crate::builder::{format_ymd, KbReadLock};
use crate::config::Config;
use crate::extract::est_tokens;
use crate::model::Role;
use anyhow::{ensure, Result};
use serde::Serialize;
use std::path::Path;

mod rewrite;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Intent {
    Auto,
    Resume,
    Decisions,
    Inbox,
    Search,
    Memory,
    /// Review a topic's decisions, corrections and verification evidence
    Reflect,
}

#[derive(Serialize)]
pub struct Answer {
    pub intent: Intent,
    pub text: String,
    #[serde(skip)]
    pub sources: Vec<String>,
}

pub struct Request {
    intent: Intent,
    cwd: String,
    topic: String,
    rewrites: Vec<(usize, String)>,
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
    // A direct question still asks for one answer when it ends with a question mark.
    // Reuse the decision engine's history-question grammar. Keep the full
    // question for ranking; it separates the topic from the requested evidence.
    if !super::question::is_direct(query) && super::decisions::subject(query) != query {
        return (Intent::Decisions, query.to_owned());
    }
    (Intent::Search, query.to_owned())
}

impl Request {
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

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
            !matches!(intent, Intent::Search | Intent::Decisions | Intent::Reflect)
                || !topic.is_empty(),
            "a nonempty topic is required for search, decisions or reflect"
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
            rewrites: Vec::new(),
            role,
            phrase,
            budget,
        })
    }

    /// Validate before taking the gate, so invalid input cannot trigger a refresh.
    pub fn with_rewrites(mut self, queries: Vec<String>) -> Result<Self> {
        ensure!(queries.len() <= 2, "at most two rewrites are allowed");
        ensure!(
            queries.is_empty() || self.intent == Intent::Search,
            "rewrites require a search query"
        );
        self.rewrites.clear();
        for (index, query) in queries.into_iter().enumerate() {
            ensure!(
                !query.trim().is_empty() && query.chars().count() <= 512,
                "rewrite must contain 1 to 512 characters"
            );
            let term = query.trim();
            if !self.topic.eq_ignore_ascii_case(term)
                && !self
                    .rewrites
                    .iter()
                    .any(|(_, q)| q.eq_ignore_ascii_case(term))
            {
                self.rewrites.push((index + 1, term.to_owned()));
            }
        }
        Ok(self)
    }

    /// A routing hint only. Never suppress an explicit lookup or access the archive.
    pub fn plan(&self, explicit_intent: bool) -> serde_json::Value {
        let topic = self.topic.to_lowercase();
        let (action, reason) = if explicit_intent
            || self.role.is_some()
            || !self.rewrites.is_empty()
            || self.intent != Intent::Search
            || super::snippet::speaker_query(&self.topic).is_some()
            || [
                "上次",
                "之前",
                "以前",
                "当时",
                "历史记录",
                "项目约定",
                "上回",
                "原话",
                "previously",
                "last time",
                "earlier decision",
                "prior conversation",
            ]
            .iter()
            .any(|s| topic.contains(s))
        {
            ("lookup", "历史证据或明确的检索要求")
        } else if [
            "翻译以下",
            "翻译下面",
            "将以下文字翻译",
            "把下面的内容翻译",
            "把下面的文字改写",
            "润色以下",
            "改写以下",
            "总结以下",
            "translate the following",
            "rewrite the following",
            "summarize the following",
        ]
        .iter()
        .any(|s| topic.starts_with(s))
        {
            ("skip", "先使用本轮给出的材料，缺少历史依据时再查")
        } else {
            ("check_context", "已有足够证据时跳过，否则只查一个项目")
        };
        serde_json::json!({"action":action,"reason":reason,"intent":self.intent,"max_tokens":self.budget})
    }

    pub fn run(self, cfg: &Config, root: &Path) -> Result<Answer> {
        let lock = KbReadLock::acquire(root)?;
        let (header, limit) = match self.intent {
            Intent::Resume => ("项目接续 · context --brief\n", 4),
            Intent::Decisions => ("历史决策 · decisions\n", 6),
            Intent::Reflect => ("任务回顾 · reflect\n", 8),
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
        let mut sources = Vec::new();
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
                        if left == 0 {
                            memory
                        } else {
                            let brief =
                                brief_with_memories(cfg, root, &opts, left, Some(&records))?;
                            sources.extend(brief.source_ids().into_iter().map(str::to_owned));
                            memory + &brief.render(left)
                        }
                    }
                }
                Intent::Decisions => {
                    let report = decision_page(cfg, root, &opts, budget, false, None)?;
                    sources.extend(report.source_ids().map(str::to_owned));
                    report.render(budget)
                }
                Intent::Reflect => {
                    super::decisions::reflect(cfg, root, &opts, budget, &mut sources)?
                }
                Intent::Inbox => {
                    // Summary-only replies count returned text but have no
                    // full-archive baseline (see references/commands.md).
                    let filter = InboxFilter::new(None, None, None, false)?
                        .with_summary(true)
                        .with_query(self.phrase);
                    let opts = SearchOptions {
                        query: String::new(),
                        ..opts
                    };
                    filtered_inbox_page(cfg, root, &opts, budget, filter, None)?.render(budget)
                }
                Intent::Search => preview(
                    cfg,
                    root,
                    &opts,
                    budget,
                    &mut sources,
                    &lock,
                    Some(&self.rewrites),
                )?,
            }
        };
        Ok(Answer {
            sources,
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
    let lock = KbReadLock::acquire(root)?;
    preview(cfg, root, opts, budget, &mut Vec::new(), &lock, None)
}

fn preview(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
    sources: &mut Vec<String>,
    lock: &KbReadLock,
    rewrites: Option<&[(usize, String)]>,
) -> Result<String> {
    let mut text = String::from("历史检索 · search\n");
    let (page, snapshot) = search_and_check(cfg, root, opts, lock, SearchMode::Preview);
    text.push_str(&snapshot?.notice());
    let page = page?;
    if let Some(queries) = rewrites {
        if rewrite::needs_evidence(opts, &page) {
            if !queries.is_empty() {
                let extra = rewrite::lookup(cfg, root, opts, &page, queries)?;
                if !extra.is_empty() {
                    return Ok(rewrite::render(
                        text,
                        extra,
                        &super::Workspace::new(cfg, opts.cwd.as_deref().unwrap_or_default()),
                        budget,
                        sources,
                    ));
                }
                text.push_str("证据不足，补查未果。\n");
            } else if !page.hits.is_empty() {
                text.push_str("证据不足，可补查一次。\n");
            }
        }
    }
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
    append_workspace(&mut text, hit, opts.cwd.is_none());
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
    let quote_start = append_quote(&mut text, hit);
    let (text, kept) = super::budgeted_text(&text, budget);
    if (!hit.snippet.is_empty() || !hit.title.is_empty()) && kept > quote_start {
        sources.push(hit.canonical_id.clone());
    }
    Ok(text)
}

fn append_workspace(text: &mut String, hit: &super::SearchHit, global: bool) {
    if hit.cwd.is_empty() && hit.original_cwd.is_some() {
        text.push_str("通用对话（手动指定）\n");
    } else if !hit.cwd.is_empty() && (global || hit.original_cwd.is_some()) {
        let note = if hit.original_cwd.is_some() {
            "（手动指定）"
        } else {
            ""
        };
        text.push_str(&format!("cwd: {}{note}\n", hit.cwd));
    }
}

fn append_quote(text: &mut String, hit: &super::SearchHit) -> usize {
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
        "{} · {} · {}\n",
        format_ymd(hit.end),
        crate::recall::reference::display_id(&hit.canonical_id),
        reference
    ));
    let quote_start = text.len();
    text.push_str(quote);
    text.push('\n');
    quote_start
}
