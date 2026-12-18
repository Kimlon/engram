//! Candidate discovery has no write path. Keep direct quotations distinct from
//! confirmed, possibly edited memory. Never promote assistant claims.
use super::{
    candidate_kind, recent_sessions, reference::seal, DecisionRange, SearchFilters, Workspace,
};
use crate::bindings::Bindings;
use crate::builder::KbReadLock;
use crate::config::Config;
use crate::db::Database;
use crate::extract::{budget_prefix, est_tokens, sentence_spans};
use crate::memory::{self, Status};
use crate::redact::Redactor;
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;

#[derive(Serialize)]
pub struct Suggestion {
    pub kind: &'static str,
    pub text: String,
    pub session_id: String,
    pub reference: String,
}

pub fn suggest(cfg: &Config, root: &Path, cwd: &str) -> Result<Vec<Suggestion>> {
    let _lock = KbReadLock::acquire(root)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let bindings = Bindings::load(&db)?;
    let project = memory::scope(cfg, cwd)?;
    let scope = Workspace::new(cfg, &project).scope(&db, &bindings)?;
    ensure!(scope.is_some(), "a project is required");
    let filters = SearchFilters {
        range: DecisionRange::default(),
        scope,
        agent: None,
        tag: None,
    };
    let saved = memory::list(cfg, root, cwd)?;
    let mut seen: HashSet<_> = saved.iter().map(|m| m.text.to_lowercase()).collect();
    let mut out = Vec::new();
    for (_, id, _) in recent_sessions(&db, &filters, 24, 0)? {
        let Some(rec) = db.load_winning_source_record(&id)? else {
            continue;
        };
        for (index, prompt) in rec.prompts.iter().enumerate().rev().take(16) {
            if prompt.contains("```") || prompt.contains("~~~") {
                continue;
            }
            for (pos, text) in sentence_spans(prompt).into_iter().rev() {
                let Some(kind) = candidate_kind(text) else {
                    continue;
                };
                if !seen.insert(text.to_lowercase()) || !Redactor::scan(text).is_empty() {
                    continue;
                }
                let at = format!("prompt #{index} @ char {}", prompt[..pos].chars().count());
                let reference = seal(&id, &at, prompt);
                if saved
                    .iter()
                    .filter_map(|m| m.source.as_ref())
                    .any(|s| s.reference == reference && s.session_id == id)
                {
                    continue;
                }
                out.push(Suggestion {
                    kind,
                    text: text.to_owned(),
                    session_id: id.clone(),
                    reference,
                });
                if out.len() == 20 {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

pub(super) fn confirmed(
    cfg: &Config,
    root: &Path,
    cwd: &str,
    topic: &str,
    budget: usize,
    inline: bool,
) -> Result<String> {
    let records = memory::list(cfg, root, cwd)?;
    let needle = topic.to_lowercase();
    let mut lines = String::new();
    let mut used = 0;
    let mut omitted = 0;
    let mut uncertain = 0;
    for r in records {
        if !needle.is_empty()
            && ![&r.key, &r.text]
                .iter()
                .any(|s| s.to_lowercase().contains(&needle))
        {
            continue;
        }
        if r.status != Status::Active {
            if matches!(
                r.status,
                Status::Pending | Status::Conflict | Status::Expired
            ) {
                uncertain += 1
            }
            continue;
        }
        let scope = if r.cwd == cwd {
            String::new()
        } else {
            format!("{} · ", r.cwd)
        };
        let line = format!(
            "- {scope}{} · {} · {} [{}]\n",
            r.key,
            r.text,
            r.updated_at.with_timezone(&chrono::Local).date_naive(),
            r.id
        );
        let cost = est_tokens(&line);
        if used + cost + 40 <= budget {
            used += cost;
            lines.push_str(&line)
        } else {
            omitted += 1;
        }
    }
    if lines.is_empty() && omitted == 0 && uncertain == 0 && inline {
        return Ok(String::new());
    }
    let mut header = if lines.is_empty() && omitted == 0 {
        "当前范围无有效记忆。\n".to_owned()
    } else {
        "已确认的项目记忆\n".to_owned()
    };
    if omitted + uncertain > 0 {
        header.push_str(&format!(
            "{uncertain} 条待核实、冲突或过期，{omitted} 条未展示。可查 memory list。\n"
        ));
    }
    if est_tokens(&header) + est_tokens(&lines) > budget {
        return Ok(budget_prefix("记忆预算不足。\n", budget).to_string());
    }
    Ok(header + &lines)
}
