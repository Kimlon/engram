use crate::{cli_gate_guard, print_receipt};
use anyhow::{ensure, Result};
use clap::{Args, Subcommand};
use engram::{
    config::Config,
    inspect::Check,
    memory::{self, Action, Draft, Kind, Source},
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
    /// Show unconfirmed candidate user quotes without saving them
    Suggest {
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

impl MemoryArgs {
    pub fn run(self, cfg: &Config, root: &Path) -> Result<ExitCode> {
        let cwd = &self.cwd;
        let action = match self.command {
            Edit::List => return print_receipt(&memory::list(cfg, root, cwd)?),
            Edit::Suggest { force_gate } => {
                let _gate = match cli_gate_guard(cfg, root, force_gate, true, &["suggestions"])? {
                    ControlFlow::Continue(lock) => lock,
                    ControlFlow::Break(code) => return Ok(code),
                };
                return print_receipt(&recall::suggest(cfg, root, cwd)?);
            }
            Edit::Add(fields) => Action::Add(fields.into()),
            Edit::Replace { id, fields } => Action::Replace(id, fields.into()),
            Edit::Confirm { id } => Action::Confirm(id),
            Edit::Revoke { id } => Action::Revoke(id),
            Edit::Forget { id, apply } => {
                ensure!(apply, "permanent removal requires --apply");
                Action::Forget(id)
            }
        };
        print_receipt(&memory::change(cfg, root, cwd, action)?)
    }
}
