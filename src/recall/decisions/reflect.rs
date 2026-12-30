//! Topic review uses complete status groups, never a truncated timeline or a
//! generated conclusion. A quoted check cannot survive a later correction.
use super::{collect_report, status, DecisionRange, DecisionStatus, Event, Kind, StatusItem};
use crate::config::Config;
use crate::extract::{budget_prefix, est_tokens};
use crate::memory::{self, Record, Status};
use crate::recall::SearchOptions;
use anyhow::Result;
use std::path::Path;

const PARTIAL: &str = "部分证据未显示。可增加 max_tokens 或用 decisions --status 回查。\n";

// One subject in one directory. Retain a correction together with the
// previous choice, but never borrow verification from before that change.
fn selection<'a>(item: &StatusItem, events: &'a [Event]) -> Vec<(&'a Event, bool)> {
    let history = || item.evidence.iter().map(|&index| &events[index]);
    if item.status == DecisionStatus::Uncertain {
        return history().map(|e| (e, false)).collect();
    }
    let changed = history().rposition(|e| e.kind == Kind::UserUpdate);
    let prior = changed.and_then(|i| {
        history()
            .take(i)
            .rposition(|e| matches!(e.kind, Kind::UserUpdate | Kind::Decision))
    });
    let last = |kind| history().rposition(|e| e.kind == kind);
    let choice = changed.or_else(|| last(Kind::Decision));
    let implementation = last(Kind::Implementation);
    let check = match item.status {
        DecisionStatus::Verified => last(Kind::Verification),
        DecisionStatus::Pending => last(Kind::Pending),
        _ => None,
    };
    history()
        .enumerate()
        .filter_map(|(i, e)| {
            let current = changed.is_none_or(|c| i >= c);
            let before = prior == Some(i);
            (before || choice == Some(i) || (current && [implementation, check].contains(&Some(i))))
                .then_some((e, before))
        })
        .collect()
}

fn differs(record: &Record, event: &Event) -> bool {
    if event.kind != Kind::UserUpdate || event.cwd != record.cwd || event.clipped {
        return false;
    }
    let Some(old) = status::preference(&record.text) else {
        return false;
    };
    let key = status::subject(&record.text);
    !key.is_empty()
        && status::subject(&event.text) == key
        && status::preference(&event.text) == Some(!old)
}

pub(in crate::recall) fn reflect(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
    sources: &mut Vec<String>,
) -> Result<String> {
    let cwd = opts.cwd.as_deref().expect("project-scoped request");
    let local = crate::recall::Workspace::new(cfg, cwd);
    let (mut report, topic) = collect_report(cfg, root, opts, DecisionRange::default(), true)?;
    report.order();
    report.prepare_status(Some(&topic));
    let records = memory::list(cfg, root, cwd)?;
    let relevant = records.iter().filter(|r| {
        !r.folded()
            && !matches!(
                r.status,
                Status::Superseded | Status::Revoked | Status::Forgotten
            )
            && (topic.matches(&r.text) || topic.matches(&r.key))
    });
    let mut body = report.status_intro();
    if report.candidates.len() == opts.limit {
        body.push_str(&format!(
            "本次仅核对 {} 个候选会话。可用 decisions --status --deep 扩大范围。\n",
            opts.limit
        ));
    }
    if report.truncated {
        body.push_str("归档来源不完整。\n");
    }
    let header_len = body.len();
    if est_tokens(&body) + est_tokens(PARTIAL) > budget {
        return Ok(budget_prefix("预算不足，请增加 max_tokens。", budget).to_owned());
    }
    let mut left = budget - est_tokens(&body) - est_tokens(PARTIAL);
    let mut skipped = false;
    let mut displayed = Vec::new();
    for item in report.items.as_deref().unwrap_or_default() {
        let selected = selection(item, &report.events);
        let mut block = format!("\n## {}\n", item.status.label());
        let scope = &selected[0].0.cwd;
        if !local.only_root(scope) {
            block.push_str(&format!("{scope}\n"));
        }
        for (event, before) in &selected {
            if *before {
                block.push_str("更正前 · ");
            }
            block.push_str(&event.session_id);
            block.push('\n');
            block.push_str(&event.line());
        }
        let cost = est_tokens(&block);
        if cost > left {
            skipped = true;
            continue;
        }
        left -= cost;
        body.push_str(&block);
        for (event, before) in selected {
            sources.push(event.source_id.clone());
            if !before {
                displayed.push(event);
            }
        }
    }
    // Never present a saved rule on its own if competing history did not fit.
    if !skipped {
        for record in relevant {
            let label = if record.status != Status::Active {
                "记忆待核实，暂不采用"
            } else if displayed.iter().any(|e| differs(record, e)) {
                "项目记忆与用户修正取值不一致，请复核"
            } else {
                "项目记忆"
            };
            let line = if record.status == Status::Active {
                format!(
                    "\n{label}\n{}",
                    crate::recall::memories::active_line(record, cwd)
                )
            } else {
                format!("\n{label} [{}]。可查 memory list。\n", record.id)
            };
            let cost = est_tokens(&line);
            if cost > left {
                skipped = true;
                break;
            }
            left -= cost;
            body.push_str(&line);
        }
    }
    if skipped {
        body.push_str(PARTIAL);
    } else if !report.truncated && body.len() == header_len {
        body.push_str("本次范围内未找到相关决定、验证记录或记忆。\n");
    }
    Ok(body)
}
