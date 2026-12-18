use crate::print_receipt;
use anyhow::Result;
use clap::{Args, Subcommand};
use engram::{
    config::Config,
    privacy::{self, Selector},
};
use std::{path::Path, process::ExitCode};

#[derive(Args)]
#[group(required = true, multiple = false)]
pub struct Scope {
    /// Project root including subdirectories and manually assigned sessions
    #[arg(long)]
    cwd: Option<String>,
    /// Source file or directory
    #[arg(long)]
    path: Option<String>,
    /// Client name
    #[arg(long)]
    agent: Option<String>,
}
impl Scope {
    fn selector(self) -> Selector {
        if let Some(dir) = self.cwd {
            Selector::Project(dir)
        } else if let Some(path) = self.path {
            Selector::Path(path)
        } else {
            Selector::Agent(self.agent.expect("exactly one selector"))
        }
    }
}
#[derive(Subcommand)]
pub enum Action {
    /// List exclusions and fingerprints of forgotten sessions
    List,
    /// Preview a new exclusion. --apply rebuilds and removes the old in-KB database backup
    Exclude {
        #[command(flatten)]
        scope: Scope,
        #[arg(long)]
        apply: bool,
    },
    /// Lift a scope exclusion. Does not undo individual forget requests
    Include {
        #[command(flatten)]
        scope: Scope,
        #[arg(long)]
        apply: bool,
    },
    /// Forget all copies of a full canonical session ID in this archive. --apply also drops linked memories and the old in-KB database backup
    Forget {
        session_id: String,
        #[arg(long)]
        apply: bool,
    },
}
impl Action {
    pub fn run(self, cfg: &Config, root: &Path) -> Result<ExitCode> {
        let (selector, include, apply) = match self {
            Self::List => return print_receipt(&privacy::list(root)?),
            Self::Exclude { scope, apply } => (scope.selector(), false, apply),
            Self::Include { scope, apply } => (scope.selector(), true, apply),
            Self::Forget { session_id, apply } => (Selector::Session(session_id), false, apply),
        };
        print_receipt(&privacy::edit(cfg, root, selector, include, apply)?)
    }
}
