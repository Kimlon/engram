//! A transcript may declare its own workspace. A tool's working directory
//! is weaker evidence: expose it only to the manual workspace review.
use super::{read_bounded_lines, MAX_JSONL_BYTES, MAX_JSONL_LINE_BYTES};
use crate::bindings::{evidence_directory, generic_directory};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Deserializer};
use std::fs::{self, File};
use std::path::{Component, Path};

// Typed fields reject duplicate keys. Never parse paths from message content,
// tool output, command text, or the paths of files the agent edited.
#[derive(Deserialize)]
struct Step {
    #[serde(rename = "type")]
    kind: String,
    source: Option<String>,
    status: Option<String>,
    #[serde(default, deserialize_with = "directory")]
    cwd: Option<String>,
    #[serde(default, deserialize_with = "directory")]
    workspace: Option<String>,
    #[serde(default)]
    tool_calls: Vec<Call>,
}

#[derive(Deserialize)]
struct Call {
    name: String,
    #[serde(default)]
    args: Args,
}

#[derive(Default, Deserialize)]
struct Args {
    #[serde(default, deserialize_with = "directory")]
    cwd: Option<String>,
}

fn directory<'de, D: Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    // A missing key is fine. A present null or malformed directory must
    // not turn a conflict into an apparently unique project.
    String::deserialize(de).map(Some)
}

fn normalize(raw: &str) -> Result<String> {
    ensure!(
        raw.trim() == raw
            && !raw.contains(['\u{fffd}', '…'])
            && !raw.contains("<truncated")
            && !raw.ends_with("..."),
        "incomplete workspace path"
    );
    evidence_directory(raw).context("invalid workspace path")
}

impl Step {
    fn trusted(&self) -> bool {
        self.status.as_deref().is_none_or(|s| s == "DONE")
            && matches!(
                (self.kind.as_str(), self.source.as_deref()),
                ("USER_INPUT", None | Some("USER_EXPLICIT"))
                    | ("PLANNER_RESPONSE", None | Some("MODEL"))
                    | (
                        "SYSTEM_MESSAGE" | "SESSION_METADATA",
                        None | Some("SYSTEM" | "SYSTEM_SDK")
                    )
            )
    }

    fn declared(&self) -> impl Iterator<Item = &str> {
        self.cwd.iter().chain(&self.workspace).map(String::as_str)
    }
}

#[derive(Default)]
pub(super) struct Workspace {
    root: Option<String>,
    ambiguous: bool,
}

impl Workspace {
    pub(super) fn observe(&mut self, line: &str) {
        let Ok(step) = serde_json::from_str::<Step>(line) else {
            self.ambiguous = true;
            return;
        };
        if !step.trusted() {
            return;
        }
        for path in step.declared() {
            let Ok(cwd) = normalize(path) else {
                self.ambiguous = true;
                return;
            };
            if self.root.as_ref().is_some_and(|root| root != &cwd) {
                self.ambiguous = true;
                return;
            }
            self.root = Some(cwd);
        }
    }

    pub(super) fn resolve(self) -> String {
        self.root
            .filter(|cwd| !self.ambiguous && !generic_directory(cwd))
            .unwrap_or_default()
    }
}

fn collect(line: &[u8], dirs: &mut Vec<String>) -> Result<()> {
    let step: Step = serde_json::from_slice(line)?;
    if !step.trusted() {
        return Ok(());
    }
    for path in step.declared() {
        dirs.push(normalize(path)?);
    }
    if step.kind == "PLANNER_RESPONSE"
        && step.source.as_deref() == Some("MODEL")
        && step.status.as_deref() == Some("DONE")
    {
        for call in step.tool_calls {
            let Some(raw) = call.args.cwd else { continue };
            ensure!(!call.name.trim().is_empty(), "missing tool name");
            // Antigravity serializes some individual arguments as JSON strings.
            let cwd = if raw.starts_with('"') {
                serde_json::from_str::<String>(&raw)?
            } else {
                raw
            };
            dirs.push(normalize(&cwd)?);
        }
    }
    Ok(())
}

pub(crate) fn directories(path: &Path) -> Result<Vec<String>> {
    ensure!(
        path.is_absolute()
            && !path.components().any(|c| c == Component::ParentDir)
            && path.ends_with(".system_generated/logs/transcript.jsonl")
            && fs::symlink_metadata(path)?.is_file(),
        "invalid Antigravity transcript"
    );
    for dir in path.ancestors().skip(1).take(4) {
        ensure!(
            fs::symlink_metadata(dir)?.is_dir(),
            "invalid transcript parent"
        );
    }
    let mut dirs = Vec::new();
    let mut result = Ok(());
    read_bounded_lines(
        File::open(path)?,
        MAX_JSONL_BYTES,
        MAX_JSONL_LINE_BYTES,
        |line| {
            if result.is_ok() && !line.iter().all(u8::is_ascii_whitespace) {
                result = collect(line, &mut dirs);
            }
        },
    )?;
    result?;
    Ok(dirs)
}
