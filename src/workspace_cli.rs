use super::writeln_stdout;
use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use engram::bindings::{self, Change, WorkspaceRecord};
use engram::config::Config;
use engram::recall::workspace_matches;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum Action {
    /// Review unassigned sessions and possible projects without changing the archive
    Review {
        #[arg(long)]
        agent: Option<String>,
        /// Show only directory evidence matching this project path or alias
        #[arg(long)]
        cwd: Option<String>,
        /// Create an editable JSON checklist (never overwrites an existing file)
        #[arg(long)]
        export: Option<PathBuf>,
    },
    /// Preview approved checklist entries, or apply all of them atomically
    Apply {
        file: PathBuf,
        /// Write the approved entries after rechecking their session IDs and content
        #[arg(long)]
        confirm: bool,
    },
    /// List manual assignments, including sessions currently absent from the index
    List {
        /// Show indexed sessions with neither an original nor a manual workspace
        #[arg(long)]
        missing: bool,
        /// Filter by client name
        #[arg(long)]
        agent: Option<String>,
    },
    /// Show possible moves and configured directory links without merging projects
    Related {
        /// Also compare complete archived conversations across clients (read-only)
        #[arg(long, conflicts_with = "agent")]
        copies: bool,
        /// An explicit project directory or configured alias
        #[arg(long)]
        cwd: String,
        /// Restrict session counts and archive evidence to this client
        #[arg(long)]
        agent: Option<String>,
    },
    /// Assign or correct a workspace using the full session ID
    Bind {
        session_id: String,
        /// Directory path or single-root workspace alias
        #[arg(long)]
        cwd: String,
    },
    /// Keep this conversation outside all projects and out of the review queue
    General { session_id: String },
    /// Return to the workspace supplied by the source
    Unbind { session_id: String },
    /// Undo this session's last manual change once
    Undo { session_id: String },
}

fn display(item: &WorkspaceRecord) -> Result<()> {
    let original = if item.original_cwd.is_empty() {
        "未记录"
    } else {
        &item.original_cwd
    };
    let project = if item.general {
        format!("通用对话（原目录 {original}）")
    } else if item.bound {
        if item.available {
            format!("{}（手动指定，原目录 {original}）", item.cwd)
        } else {
            format!("{}（手动指定）", item.cwd)
        }
    } else if item.cwd.is_empty() {
        "未归属".to_owned()
    } else {
        format!("{}（原目录）", item.cwd)
    };
    let state = if item.available {
        item.title.as_str()
    } else {
        "当前索引中无此会话"
    };
    let undo = if item.can_undo { " · 可撤销" } else { "" };
    writeln_stdout(&format!("{}  {state}\n  {project}{undo}", item.session_id))
}

pub fn run(cfg: &Config, root: &Path, action: Action, json: bool) -> Result<()> {
    let (id, change) = match action {
        Action::Review { agent, cwd, export } => {
            ensure!(
                cwd.as_ref().is_none_or(|s| !s.trim().is_empty()),
                "cwd must not be empty"
            );
            let mut sheet = bindings::review(root, agent.as_deref())?;
            if let Some(filter) = cwd {
                // Filter the display only after all sources have voted on conflicts.
                sheet.sessions.retain_mut(|row| {
                    row.directories
                        .retain(|d| workspace_matches(cfg, &filter, &d.cwd));
                    !row.directories.is_empty()
                });
            }
            if let Some(path) = export {
                let mut opts = OpenOptions::new();
                opts.create_new(true).write(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
                let mut out = opts
                    .open(&path)
                    .with_context(|| format!("cannot create {}", path.display()))?;
                serde_json::to_writer_pretty(&mut out, &sheet)?;
                writeln!(out)?;
                out.sync_all()?;
            }
            if json {
                return writeln_stdout(&serde_json::to_string_pretty(&sheet)?);
            }
            let candidates = sheet.sessions.iter().filter(|r| r.cwd.is_some()).count();
            writeln_stdout(&format!(
                "待核对 {} 条 · 可参考的目录 {candidates} 条 · 未写入绑定",
                sheet.sessions.len()
            ))?;
            for item in sheet.sessions {
                let hint = match item.status.as_str() {
                    "candidate" => format!(
                        "候选目录 {}（{} 次）",
                        item.cwd.as_deref().unwrap_or_default(),
                        item.observations
                    ),
                    "conflict" => format!("涉及 {} 个目录，需人工判断", item.distinct),
                    "generic" => "仅有通用目录或临时目录".to_owned(),
                    "unavailable" => "目录证据不可用".to_owned(),
                    _ => "没有可用的目录证据".to_owned(),
                };
                writeln_stdout(&format!(
                    "{}  {}  {}\n  {}\n  {hint}",
                    item.session_id, item.ended_at, item.title, item.request
                ))?;
                if item.status == "conflict" {
                    for dir in item.directories {
                        writeln_stdout(&format!("    {}（{} 次）", dir.cwd, dir.observations))?;
                    }
                }
            }
            return Ok(());
        }
        Action::Apply { file, confirm } => {
            let input =
                fs::read(&file).with_context(|| format!("cannot read {}", file.display()))?;
            let sheet = serde_json::from_slice(&input).map_err(|e| {
                anyhow::anyhow!("invalid review at line {}, column {}", e.line(), e.column())
            })?;
            let sessions = bindings::apply_review(root, sheet, confirm)?;
            let total = sessions.len();
            if json {
                return writeln_stdout(&serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": !confirm, "total": total, "sessions": sessions
                }))?);
            }
            if confirm {
                writeln_stdout(&format!("已标记 {total} 条会话，可按会话 ID 撤销"))?;
            } else {
                writeln_stdout(&format!("预览 {total} 条变更 · 未写入，确认后加 --confirm"))?;
            }
            for item in sessions {
                display(&item)?;
            }
            return Ok(());
        }
        Action::List { missing, agent } => {
            let sessions = bindings::list(root, missing, agent.as_deref())?;
            let total = sessions.len();
            if json {
                return writeln_stdout(&serde_json::to_string_pretty(
                    &serde_json::json!({"sessions": sessions, "total": total}),
                )?);
            }
            let kind = if missing { "未归属" } else { "手动标记" };
            writeln_stdout(&format!("{kind} · {total} 条会话"))?;
            for item in &sessions {
                display(item)?;
            }
            return Ok(());
        }
        Action::Related { cwd, agent, copies } => {
            let candidates = if copies {
                bindings::related_with_copies(cfg, root, &cwd)?
            } else {
                bindings::related(cfg, root, &cwd, agent.as_deref())?
            };
            let total = candidates.len();
            if json {
                return writeln_stdout(&serde_json::to_string_pretty(
                    &serde_json::json!({"total": total, "candidates": candidates}),
                )?);
            }
            writeln_stdout(&format!("关联目录 {total} 个 · 仅供核对，未变更检索范围"))?;
            for item in candidates {
                writeln_stdout(&format!(
                    "{} · {} 条会话 · 手工改绑 {} 条 · 异目录副本 {} 条",
                    item.cwd, item.sessions, item.rebindings, item.source_copies
                ))?;
                if let Some(count) = item.cross_client_copies {
                    writeln_stdout(&format!("  跨客户端同文线索 {count} 组，需人工核对"))?;
                }
                if !item.aliases.is_empty() {
                    writeln_stdout(&format!("  项目别名 {}", item.aliases.join("、")))?;
                }
            }
            return Ok(());
        }
        Action::Bind { session_id, cwd } => (session_id, Change::Bind(cwd)),
        Action::General { session_id } => (session_id, Change::General),
        Action::Unbind { session_id } => (session_id, Change::Unbind),
        Action::Undo { session_id } => (session_id, Change::Undo),
    };
    let item = bindings::change(cfg, root, &id, change)?;
    if json {
        writeln_stdout(&serde_json::to_string_pretty(&item)?)
    } else {
        display(&item)
    }
}
