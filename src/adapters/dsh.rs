//! DeepSeek Harness stores consecutive Zstandard frames or plain JSONL. The
//! optional SQLite backend exposes the same logical header and event payloads.
mod sqlite;

use super::{make_session, MAX_DSH_BYTES, MAX_JSONL_LINE_BYTES};
use crate::model::{RawSession, Turn};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

pub(crate) fn generation(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".zstd")
        .unwrap_or(name)
        .strip_suffix(".jsonl")?;
    if stem == "session" {
        return Some(0);
    }
    let number = stem.strip_prefix("session.v")?;
    let version = number.parse::<u32>().ok()?;
    (version > 0 && number == version.to_string()).then_some(version)
}

pub(super) fn files(root: &Path, unsupported: &mut super::UnsupportedLogs) -> Vec<PathBuf> {
    // Migrations leave immutable earlier generations beside the live log.
    let mut latest: HashMap<PathBuf, (u32, PathBuf)> = HashMap::new();
    let database = root.join(".segments/sessions.sqlite");
    let mut files = Vec::new();
    for entry in WalkDir::new(root).max_depth(3).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.into_path();
        if unsupported.observe("dsh", &path) {
            continue;
        }
        if path == database {
            files.push(path);
        } else if let Some(version) = generation(&path) {
            let dir = path.parent().unwrap();
            if latest
                .get(dir)
                .is_none_or(|(v, p)| (version, &path) > (*v, p))
            {
                latest.insert(dir.to_owned(), (version, path));
            }
        }
    }
    files.extend(latest.into_values().map(|(_, path)| path));
    files
}

pub(super) fn parse(path: &Path, ext: &str, subagent: &mut bool) -> Result<Vec<RawSession>> {
    if matches!(ext, "sqlite" | "db") {
        return sqlite::parse(path);
    }
    let file = File::open(path)?;
    let (session, _) = if matches!(ext, "zstd" | "zst") {
        read_jsonl(super::zstd_reader(file, 26, MAX_DSH_BYTES)?, false)?
    } else {
        read_jsonl(file, false)?
    };
    *subagent = session.subagent;
    Ok(session.finish(path, 1).into_iter().collect())
}

fn read_jsonl(reader: impl Read, cold: bool) -> Result<(Session, usize)> {
    let limit = if cold {
        256 * 1024 * 1024
    } else {
        MAX_DSH_BYTES
    };
    let mut reader = BufReader::new(reader.take(limit + 1));
    let mut line = Vec::new();
    let mut total = 0;
    let mut count = 0;
    let mut session: Option<Session> = None;
    loop {
        line.clear();
        let n = (&mut reader)
            .take(MAX_JSONL_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        ensure!(
            total <= limit && n <= MAX_JSONL_LINE_BYTES,
            "DSH log or event exceeds size limit"
        );
        ensure!(
            !cold || line.ends_with(b"\n"),
            "incomplete DSH cold archive"
        );
        let row: Value = serde_json::from_slice(&line)
            .with_context(|| format!("invalid DSH JSON at line {}", count + 1))?;
        if let Some(log) = &mut session {
            let kind = row["type"].as_str().context("missing DSH event type")?;
            ensure!(kind != "session", "duplicate DSH header");
            if cold {
                ensure!(
                    row["seq"].as_u64() == Some(count as u64),
                    "DSH cold event gap"
                );
            }
            log.event(kind, millis(&row["time"]), &row["data"])?;
            count += 1;
        } else {
            ensure!(cold || row["type"] == "session", "missing DSH header");
            session = Some(Session::new(&row)?);
        }
    }
    Ok((session.context("empty DSH log")?, count))
}

fn millis(value: &Value) -> Option<f64> {
    value.as_u64().map(|n| n as f64 / 1000.0)
}

struct Session {
    id: String,
    title: String,
    cwd: String,
    start: f64,
    end: f64,
    prompts: Vec<String>,
    answers: Vec<String>,
    timeline: Vec<Turn>,
    subagent: bool,
}

fn needs_data(kind: &str) -> bool {
    matches!(
        kind,
        "user/message"
            | "assistant/message"
            | "session/title"
            | "workspace-root/change"
            | "working-directory/change"
    )
}

impl Session {
    fn new(header: &Value) -> Result<Self> {
        ensure!(
            matches!(header["version"].as_u64(), Some(0..=4)),
            "unsupported DSH format version"
        );
        let id = header["id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .context("missing DSH session ID")?;
        let start = millis(&header["createdAt"]).context("invalid DSH creation time")?;
        Ok(Self {
            id: id.to_owned(),
            title: String::new(),
            cwd: header["cwd"].as_str().unwrap_or_default().to_owned(),
            start,
            end: start,
            prompts: Vec::new(),
            answers: Vec::new(),
            timeline: Vec::new(),
            subagent: header["origin"] == "subagent"
                || header["delegationDepth"].as_u64().unwrap_or(0) > 0,
        })
    }

    fn event(&mut self, kind: &str, time: Option<f64>, data: &Value) -> Result<()> {
        if let Some(time) = time {
            self.end = self.end.max(time);
        }
        if self.subagent || !needs_data(kind) {
            return Ok(());
        }
        let content = match kind {
            "session/title" => {
                self.title = data["title"]
                    .as_str()
                    .context("missing DSH title")?
                    .to_owned();
                return Ok(());
            }
            "workspace-root/change" | "working-directory/change" => {
                self.cwd = data["cwd"].as_str().context("missing DSH cwd")?.to_owned();
                return Ok(());
            }
            "user/message" if data["source"]["kind"] == "user" => &data["content"],
            "assistant/message" => &data["message"]["content"],
            _ => return Ok(()),
        };
        // The stream repeats the answer. Other blocks include reasoning, tool
        // arguments and attachments, including blocks with their own text.
        let blocks = content.as_array().context("invalid DSH message content")?;
        let text = blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.trim().is_empty() {
            if kind == "user/message" {
                self.timeline.push(Turn::prompt(self.prompts.len(), time));
                self.prompts.push(text);
            } else {
                self.timeline
                    .push(Turn::assistant(self.answers.len(), time));
                self.answers.push(text);
            }
        }
        Ok(())
    }

    fn finish(self, path: &Path, priority: u8) -> Option<RawSession> {
        if self.timeline.is_empty() {
            return None;
        }
        make_session(
            path,
            "dsh",
            self.id,
            self.title,
            self.cwd,
            self.prompts,
            self.answers,
            Some(self.start),
            Some(self.end),
            self.timeline.len(),
            priority,
        )
        .map(|s| s.with_timeline(self.timeline))
    }
}
