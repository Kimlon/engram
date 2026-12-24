//! Discovery is metadata-only. Only probe pays the cost of parsing each file.
use super::{dsh, ParseOutcome, JUNK_FILENAMES};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, Serialize)]
pub struct UnsupportedLogs {
    pub total: usize,
    pub by_agent: BTreeMap<String, usize>,
    #[serde(skip)]
    paths: HashSet<(String, PathBuf)>,
    #[serde(skip)]
    originals: HashSet<PathBuf>,
}

impl UnsupportedLogs {
    // Only recognizable conversation names in a client's normal search area.
    // Do not read the body or echo filenames into status or build warnings.
    pub(super) fn observe(&mut self, agent: &str, path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let Some((stem, suffix)) = name.rsplit_once('.') else {
            return false;
        };
        if !matches!(
            suffix.to_ascii_lowercase().as_str(),
            "zst" | "zstd" | "gz" | "bz2" | "xz" | "lz4" | "br" | "zip" | "lzma"
        ) || JUNK_FILENAMES.contains(&stem)
        {
            return false;
        }
        let parent = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str());
        let base = path.with_extension("");
        let candidate = match agent {
            "codex" => {
                stem.starts_with("rollout-")
                    && stem.ends_with(".jsonl")
                    && !super::compressed_rollout(path)
            }
            "claude" | "workbuddy" => stem.ends_with(".jsonl"),
            "gemini" | "qwen" => parent == Some("chats") && stem.ends_with(".json"),
            "cline" => stem == "api_conversation_history.json",
            "copilot" => parent == Some("chatSessions") && stem.ends_with(".json"),
            "continue" => stem.ends_with(".json"),
            "antigravity" => stem == "transcript.jsonl",
            "dsh" => dsh::generation(&base).is_some() && dsh::generation(path).is_none(),
            "chatgpt" | "claude_web" => {
                stem.ends_with(".json") && !super::export_archive(path, agent)
            }
            "aider" => stem.ends_with(".md"),
            _ => stem.ends_with(".jsonl") || stem.ends_with(".json"),
        };
        if candidate && self.paths.insert((agent.to_owned(), path.to_owned())) {
            self.total += 1;
            *self.by_agent.entry(agent.to_owned()).or_default() += 1;
            self.originals.insert(base);
        }
        candidate
    }

    pub(crate) fn may_replace(&self, path: &Path) -> bool {
        self.originals.contains(path)
            || (matches!(
                path.extension().and_then(|x| x.to_str()),
                Some("zst" | "zstd")
            ) && self.originals.contains(&path.with_extension("")))
    }

    pub fn warning(&self) -> Option<String> {
        (self.total > 0).then(|| {
            format!(
                "发现 {} 个暂不支持的压缩日志，未解析。请核对来源格式（engram probe --json）。",
                self.total
            )
        })
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Coverage {
    pub files: usize,
    pub parsed: usize,
    pub empty: usize,
    pub subagent: usize,
    pub failed: usize,
    #[serde(skip)]
    pub sessions: usize,
}

impl Coverage {
    pub fn inspect(&mut self, path: &Path, agent: &str) -> anyhow::Result<()> {
        self.files += 1;
        let mut subagent = false;
        match super::parse_checked(path, Some(agent), &mut subagent) {
            Ok(ParseOutcome::Sessions(v) | ParseOutcome::Mixed(v, _)) => {
                self.parsed += 1;
                self.sessions += v.len();
            }
            Ok(ParseOutcome::Excluded(_)) => self.subagent += 1,
            Ok(ParseOutcome::Empty) if subagent => self.subagent += 1,
            Ok(ParseOutcome::Empty) => self.empty += 1,
            Err(e) => {
                self.failed += 1;
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn merge(&mut self, other: Self) {
        self.files += other.files;
        self.parsed += other.parsed;
        self.empty += other.empty;
        self.subagent += other.subagent;
        self.failed += other.failed;
        self.sessions += other.sessions;
    }
}
