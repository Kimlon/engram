use crate::{cli_gate_result, print_receipt};
use anyhow::{ensure, Result};
use clap::{Args, Subcommand};
use engram::{
    config::Config,
    inspect::Check,
    memory::{
        self, Action, DecayType, Draft, EnforcementKind, EnforcementState, Kind, Record, Source,
    },
    recall,
};
use std::{ops::ControlFlow, path::Path, process::ExitCode};

#[derive(Args)]
pub struct MemoryArgs {
    /// Absolute workspace, alias, or current directory
    #[arg(long, global = true, default_value = ".")]
    cwd: String,
    #[command(subcommand)]
    command: Edit,
}

#[derive(Subcommand)]
enum Edit {
    /// Review all records and their current status
    List,
    /// Inspect conflicts, expiry and possible duplicate rules without editing memory (JSON)
    Health,
    /// Rank candidate user quotes and show their sources without saving them
    Suggest {
        /// Only count dated user messages since e.g. 30d, 2w or YYYY-MM-DD
        #[arg(long)]
        since: Option<String>,
        /// Review cross-session rules against a project file without writing or refreshing
        #[arg(long)]
        rules: bool,
        /// Compare differently worded user quotes across sessions without refreshing
        #[arg(long, conflicts_with = "rules")]
        related: bool,
        /// Project-relative AGENTS.md or SKILL.md to compare (default: AGENTS.md)
        #[arg(long, requires = "rules", value_name = "PATH")]
        target: Option<String>,
        /// Bypass the dormant gate only when explicitly requested
        #[arg(long)]
        force_gate: bool,
    },
    /// Save an explicitly confirmed memory
    Add(Fields),
    /// Replace a memory with the same key, retaining its history
    Replace {
        id: String,
        #[command(flatten)]
        fields: Fields,
    },
    /// Reconfirm this selection and supersede competing values of the same key
    Confirm { id: String },
    /// Link a verified rule or pitfall to an existing constraint. No code is run
    Enforce {
        id: String,
        #[arg(long, value_enum)]
        kind: EnforcementKind,
        /// Project-relative file whose current contents have been reviewed
        #[arg(long)]
        target: String,
        /// Optional case-sensitive literal identifier in that file
        #[arg(long)]
        symbol: Option<String>,
    },
    /// Remove an enforcement link and resume displaying the active memory
    Unenforce { id: String },
    /// Withdraw a memory without deleting its history
    Revoke { id: String },
    /// Permanently remove this record from the memory store
    Forget {
        id: String,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Args)]
struct Fields {
    key: String,
    text: String,
    #[arg(long, value_enum)]
    kind: Kind,
    /// What could make this memory stale. Does not set an expiry
    #[arg(long, value_enum, default_value_t = DecayType::Unknown)]
    decay_type: DecayType,
    #[arg(long, requires = "at")]
    session: Option<String>,
    #[arg(long, requires = "session")]
    at: Option<String>,
    /// Effective through this local date (YYYY-MM-DD)
    #[arg(long)]
    expires: Option<chrono::NaiveDate>,
    /// Require a project-relative file to exist
    #[arg(long, group = "evidence")]
    file: Option<String>,
    /// Require this commit to be an ancestor of the current HEAD
    #[arg(long, group = "evidence")]
    commit: Option<String>,
    /// Require the local manifest version to match
    #[arg(long, group = "evidence")]
    version_is: Option<String>,
}

impl From<Fields> for Draft {
    fn from(f: Fields) -> Self {
        Self {
            key: f.key,
            kind: f.kind,
            decay_type: f.decay_type,
            text: f.text,
            source: f.session.zip(f.at).map(|(session_id, reference)| Source {
                session_id,
                reference,
            }),
            expires: f.expires,
            check: f
                .file
                .map(Check::File)
                .or_else(|| f.commit.map(Check::Commit))
                .or_else(|| f.version_is.map(Check::Version)),
        }
    }
}

// Preserve the original flat JSON shape. Derived properties only belong to
// receipts, never to the durable record an older client may still read.
#[derive(serde::Serialize)]
struct Receipt {
    #[serde(flatten)]
    record: Record,
    #[serde(skip_serializing_if = "Option::is_none")]
    disposition: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enforcement_state: Option<EnforcementState>,
}

impl From<Record> for Receipt {
    fn from(mut record: Record) -> Self {
        record.decay_type.get_or_insert(DecayType::Unknown);
        Self {
            disposition: record.enforcement.as_ref().map(|_| "enforced"),
            enforcement_state: record.enforcement_state,
            record,
        }
    }
}

impl MemoryArgs {
    pub fn run(self, cfg: &Config, root: &Path) -> Result<ExitCode> {
        let cwd = &self.cwd;
        let action = match self.command {
            Edit::List => {
                let records = memory::list(cfg, root, cwd)?;
                return print_receipt(&records.into_iter().map(Receipt::from).collect::<Vec<_>>());
            }
            Edit::Health => {
                let records = memory::list(cfg, root, cwd)?;
                return print_receipt(&memory::health(&records));
            }
            Edit::Suggest {
                since,
                rules,
                related,
                target,
                force_gate,
            } => {
                ensure!(
                    since.as_deref().is_none_or(|s| !s.trim().is_empty()),
                    "missing --since value"
                );
                let range = recall::DecisionRange::parse(since.as_deref(), None)?;
                let gate = if rules || related {
                    recall::gate_for_snapshot(root, force_gate)?
                } else {
                    recall::gate_for_read(cfg, root, force_gate, &mut 0)?
                };
                let list = if related { "pairs" } else { "suggestions" };
                let _gate = match cli_gate_result(gate, true, &[list])? {
                    ControlFlow::Continue(lock) => lock,
                    ControlFlow::Break(code) => return Ok(code),
                };
                let target = rules.then_some(target.as_deref().unwrap_or("AGENTS.md"));
                let suggestions = recall::suggest_in(cfg, root, cwd, range, target)?;
                if related {
                    return print_receipt(&recall::Suggestion::related(cfg, &suggestions));
                }
                return print_receipt(&suggestions);
            }
            Edit::Add(fields) => Action::Add(fields.into()),
            Edit::Replace { id, fields } => Action::Replace(id, fields.into()),
            Edit::Confirm { id } => Action::Confirm(id),
            Edit::Enforce {
                id,
                kind,
                target,
                symbol,
            } => Action::Enforce {
                id,
                kind,
                target,
                symbol,
            },
            Edit::Unenforce { id } => Action::Unenforce(id),
            Edit::Revoke { id } => Action::Revoke(id),
            Edit::Forget { id, apply } => {
                ensure!(apply, "permanent removal requires --apply");
                Action::Forget(id)
            }
        };
        print_receipt(&Receipt::from(memory::change(cfg, root, cwd, action)?))
    }
}
