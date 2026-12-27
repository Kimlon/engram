use crate::config::{expand_tilde, SourceConfig};
use crate::extract::{clean_text, is_boilerplate};
use crate::model::{JsonlCursor, RawSession, Turn};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDateTime};
use rayon::prelude::*;
use regex::Regex;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;
use walkdir::WalkDir;

mod antigravity;
mod diagnostics;
mod dsh;
pub(crate) mod export_zip;
pub(crate) use antigravity::directories as antigravity_directories;
pub use diagnostics::{Coverage, UnsupportedLogs};
pub(crate) use dsh::generation as dsh_generation;

const MAX_DSH_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_JSONL_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const MAX_JSON_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SQLITE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub(crate) const MAX_JSONL_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_MSG_CHARS: usize = 262_144;

/// Per-client parser rule version. Bump ONLY for clients whose parser behavior changes so upgrades
/// selectively re-parse affected files without invalidating unaffected client caches.
pub fn parser_version(agent: &str) -> u32 {
    match agent {
        "codex" => 4,
        "antigravity" => 4,
        "claude" => 3,
        _ => 2,
    }
}

static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})").unwrap()
});

static CLAUDE_TYPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""type"\s*:\s*"(user|assistant|summary|system)""#).unwrap());

static AIDER_HDR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^####\s+(.*)$").unwrap());
static AIDER_STARTED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)aider chat started at\s+(\d{4}-\d{2}-\d{2}[T\s]\d{2}:\d{2}:\d{2})").unwrap()
});

const TOOL_BLOCKS: &[&str] = &[
    "tool_use",
    "tool_result",
    "function_call",
    "function_call_output",
    "reasoning",
    "thinking",
    "redacted_thinking",
    "image",
    "input_image",
    "image_blob_ref",
];

const COPILOT_SKIP_KINDS: &[&str] = &[
    "inlineReference",
    "progressTaskSerialized",
    "progressMessage",
    "toolInvocationSerialized",
    "prepareToolInvocation",
    "thinking",
    "confirmation",
    "command",
    "treeData",
    "textEditGroup",
    "codeblockUri",
];

const CHATGPT_SKIP_CONTENT_TYPES: &[&str] = &[
    "thoughts",
    "reasoning_recap",
    "code",
    "execution_output",
    "tether_browsing_display",
    "tether_quote",
    "sonic_webpage",
    "system_error",
];

const JUNK_FILENAMES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "tsconfig.json",
    "settings.json",
    "keybindings.json",
    "composer.json",
    "manifest.json",
    ".eslintrc.json",
    "launch.json",
    "tasks.json",
    "extensions.json",
    "argv.json",
    "transcript_full.jsonl",
];

#[derive(Debug, Clone)]
pub struct DiscoveredSource {
    pub agent: String,
    pub root: PathBuf,
    pub files: Vec<PathBuf>,
}

fn normalize_epoch(mut f: f64) -> Option<f64> {
    if !f.is_finite() || f < 0.0 {
        return None;
    }
    while f.abs() > 1e11 {
        f /= 1000.0;
    }
    Some(f)
}

fn parse_ts(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    match val {
        Value::Number(n) => normalize_epoch(n.as_f64()?),
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            if s.chars().all(|c| c.is_ascii_digit() || c == '.') {
                let n: f64 = s.parse().ok()?;
                return normalize_epoch(n);
            }
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                return Some(
                    dt.timestamp() as f64 + (dt.timestamp_subsec_millis() as f64 / 1000.0),
                );
            }
            for fmt in [
                "%Y-%m-%dT%H:%M:%S%.f",
                "%Y-%m-%dT%H:%M:%S",
                "%Y-%m-%d %H:%M:%S%.f",
                "%Y-%m-%d %H:%M:%S",
            ] {
                if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
                    return Some(ndt.and_utc().timestamp() as f64);
                }
            }
            None
        }
        _ => None,
    }
}

fn file_mtime_size(path: &Path) -> (f64, u64) {
    match fs::metadata(path) {
        Ok(m) => {
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            (mt, m.len())
        }
        Err(_) => (0.0, 0),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut it = s.chars();
    let head: String = it.by_ref().take(max_chars).collect();
    if it.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Apply both limits before allocating. Each callback sees one complete line,
/// including the exact terminator, for prefix hashing and secret collection.
pub(crate) fn read_bounded_lines(
    input: impl Read,
    max_bytes: u64,
    max_line: usize,
    mut cb: impl FnMut(&[u8]),
) -> Result<()> {
    let mut reader = BufReader::new(input.take(max_bytes + 1));
    let mut partial = Vec::new();
    let mut start = 0;
    loop {
        // Probe at most one byte past the line limit, even when the
        // buffered data also extends beyond the file limit.
        let mut line = reader
            .by_ref()
            .take(max_line as u64 + 1 - partial.len() as u64);
        let buf = match line.fill_buf() {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        let (part, complete) = match memchr::memchr(b'\n', buf) {
            Some(i) => (&buf[..=i], true),
            None => (buf, buf.is_empty()),
        };
        let len = partial.len() + part.len();
        if len == 0 {
            return Ok(());
        }
        if start + len as u64 > max_bytes {
            bail!("source exceeds {max_bytes} bytes during read");
        }
        if len > max_line {
            bail!("line exceeds {max_line} bytes at byte {start}");
        }
        if complete {
            if partial.is_empty() {
                cb(part);
            } else {
                partial.extend_from_slice(part);
                cb(&partial);
                partial.clear();
            }
            start += len as u64;
        } else {
            partial.extend_from_slice(part);
        }
        let consumed = part.len();
        line.consume(consumed);
    }
}

fn for_each_lossy_line(path: &Path, mut cb: impl FnMut(&str)) -> Result<()> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    read_bounded_lines(file, MAX_JSONL_BYTES, MAX_JSONL_LINE_BYTES, |bytes| {
        cb(String::from_utf8_lossy(bytes).trim_end_matches(['\r', '\n']));
    })
}

fn message_ends(text: &str) -> String {
    const GAP: &str = "\n… [中间已截断] …\n";
    let space = MAX_MSG_CHARS - GAP.chars().count();
    let (head, tail) = (space / 2, space - space / 2);
    let cut = text.char_indices().nth(head).unwrap().0;
    let restart = text.char_indices().rev().nth(tail - 1).unwrap().0;
    // Avoid retaining a partial ASCII credential at a cut. A split token
    // would no longer match the complete value collected by the scanner.
    let token = |c: char| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '<' | '>' | ',' | ';');
    let mut first = &text[..cut];
    let mut last = &text[restart..];
    if text[cut..].starts_with(token) {
        let trimmed = first.trim_end_matches(token);
        // Keep long, unbroken runs such as a log padded with repeated bytes.
        if first.len() - trimmed.len() <= 512 {
            first = trimmed;
        }
    }
    if text[..restart].ends_with(token) {
        let trimmed = last.trim_start_matches(token);
        if last.len() - trimmed.len() <= 512 {
            last = trimmed;
        }
    }
    format!("{first}{GAP}{last}")
}

/// Stable path-derived ID for formats that lack native session UUIDs (e.g., aider / generic).
fn path_derived_id(path: &Path, fallback: &str) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut h = Sha256::new();
    h.update(canonical.to_string_lossy().as_bytes());
    let digest = hex::encode(h.finalize());
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    format!("{stem}-{}", &digest[..10])
}

fn sqlite_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("sqlite") || e.eq_ignore_ascii_case("db"))
}

/// Discovery returns sorted paths with directory entries' actual file names.
/// Reuse only their common canonical parent, and only within one source scan.
#[derive(Default)]
pub(crate) struct SignatureBatch {
    parent: Option<(PathBuf, PathBuf)>,
}

impl SignatureBatch {
    pub(crate) fn signature(&mut self, path: &Path, agent: &str) -> String {
        if agent != "workbuddy" && !sqlite_file(path) {
            if let Some((file, meta)) = self.regular_file(path) {
                return hash_dependencies(agent, [(file, Some(meta))]);
            }
        }
        dependency_signature(path, agent)
    }

    /// Check a newly enumerated candidate. Database companions, entire
    /// directories and WorkBuddy are already sized by normal discovery.
    pub(crate) fn current_file(&mut self, path: &Path, agent: &str, expected: &str) -> bool {
        if matches!(agent, "workbuddy" | "opencode") || sqlite_file(path) {
            return self.signature(path, agent) == expected;
        }
        self.regular_file(path).is_some_and(|(file, meta)| {
            (within_all_limits(meta.len()) || meta.len() <= size_cap_for(path, agent))
                && hash_dependencies(agent, [(file, Some(meta))]) == expected
        })
    }

    fn regular_file(&mut self, path: &Path) -> Option<(PathBuf, fs::Metadata)> {
        // Always stat the current path, even for a previously discovered list.
        // Directories and symlinks need the full companion discovery below.
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let parent = path.parent()?;
        let normalized = match &self.parent {
            Some((last, canonical)) if last == parent => canonical.join(path.file_name()?),
            _ => {
                let canonical = fs::canonicalize(path).ok()?;
                self.parent = Some((parent.to_owned(), canonical.parent()?.to_owned()));
                canonical
            }
        };
        Some((normalized, meta))
    }
}

/// Compute a high-precision dependency signature covering a source AND its write-side companion files
/// (SQLite `-wal`, Codex `sqlite/codex.db`, OpenCode `session/` dir).
/// Intentionally omits volatile `-shm` so read-only SQLite opens never self-invalidate cache!
pub fn dependency_signature(path: &Path, agent: &str) -> String {
    let canon_root = fs::canonicalize(path).unwrap_or_else(|_| crate::config::abs_path(path));
    let mut deps: Vec<PathBuf> = Vec::new();
    if canon_root.is_dir() {
        // OpenCode also reads <sid>/message/<group>/<file>.json. A formerly
        // oversized member becoming readable must invalidate the old cache.
        let depth = if agent == "opencode" { 4 } else { 3 };
        for e in WalkDir::new(&canon_root)
            .max_depth(depth)
            .into_iter()
            .flatten()
        {
            if e.file_type().is_file() {
                deps.push(e.path().to_path_buf());
            }
        }
        if agent == "opencode" {
            // Works whether `path` is `storage/message` OR `storage/message/<sid>`!
            for anc in canon_root.ancestors().take(3) {
                let sess_dir = anc.join("session");
                if sess_dir.is_dir() {
                    for e in WalkDir::new(sess_dir).max_depth(3).into_iter().flatten() {
                        if e.file_type().is_file() {
                            deps.push(e.path().to_path_buf());
                        }
                    }
                    break;
                }
            }
        }
    } else {
        deps.push(canon_root.clone());
        if sqlite_file(&canon_root) {
            let base = canon_root.to_string_lossy();
            deps.push(PathBuf::from(format!("{base}-wal")));
            if agent == "dsh" {
                let cold = PathBuf::from(format!("{base}.cold"));
                for entry in WalkDir::new(cold).max_depth(1).into_iter().flatten() {
                    if entry.file_type().is_file()
                        && entry.file_name().to_string_lossy().ends_with(".jsonl.zst")
                    {
                        deps.push(entry.into_path());
                    }
                }
            } else if let Some(parent) = canon_root.parent() {
                let cat = parent.join("sqlite").join("codex.db");
                deps.push(cat.clone());
                deps.push(PathBuf::from(format!("{}-wal", cat.to_string_lossy())));
                if is_codex_history(&canon_root) {
                    // A change to thread ownership or cwd alone invalidates the history cache.
                    // Any discovery error is reported by the parser before accepting an update.
                    if let Ok(states) = codex_db::state_files(&canon_root) {
                        for state in states {
                            deps.push(PathBuf::from(format!("{}-wal", state.to_string_lossy())));
                            deps.push(state);
                        }
                    }
                }
            }
        } else if agent == "workbuddy" {
            if let Some(wb_db) = find_workbuddy_db(&canon_root) {
                deps.push(wb_db.clone());
                deps.push(PathBuf::from(format!("{}-wal", wb_db.to_string_lossy())));
            }
        }
    }
    deps.sort();
    deps.dedup();

    hash_dependencies(
        agent,
        deps.into_iter().map(|path| {
            let normalized = fs::canonicalize(&path).unwrap_or(path);
            let meta = fs::metadata(&normalized).ok();
            (normalized, meta)
        }),
    )
}

fn hash_dependencies(
    agent: &str,
    files: impl IntoIterator<Item = (PathBuf, Option<fs::Metadata>)>,
) -> String {
    let mut h = Sha256::new();
    h.update(agent.as_bytes());
    for (path, meta) in files {
        h.update(path.to_string_lossy().as_bytes());
        match meta {
            Some(m) => {
                let mtime_ns = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|dur| dur.as_nanos())
                    .unwrap_or(0);
                h.update(b":");
                h.update(mtime_ns.to_le_bytes());
                h.update(m.len().to_le_bytes());
                h.update(b";");
            }
            None => {
                h.update(b":missing;");
            }
        }
    }
    hex::encode(h.finalize())
}

pub fn blocks_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    match val {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let mut out = Vec::new();
            for b in arr {
                match b {
                    Value::String(s) => out.push(s.clone()),
                    Value::Object(map) => {
                        if let Some(t) = map.get("type").and_then(|v| v.as_str()) {
                            if TOOL_BLOCKS.contains(&t) {
                                continue;
                            }
                        }
                        if map.get("thought").and_then(|v| v.as_bool()) == Some(true) {
                            continue;
                        }
                        if map.contains_key("functionCall")
                            || map.contains_key("functionResponse")
                            || map.contains_key("inlineData")
                            || map.contains_key("fileData")
                        {
                            continue;
                        }
                        if let Some(t) = map.get("text").and_then(|v| v.as_str()) {
                            out.push(t.to_string());
                        } else if map.contains_key("parts") {
                            let sub = blocks_text(map.get("parts"));
                            if !sub.is_empty() {
                                out.push(sub);
                            }
                        }
                    }
                    _ => {}
                }
            }
            out.join("\n")
        }
        Value::Object(map) => {
            if let Some(t) = map.get("type").and_then(|v| v.as_str()) {
                if TOOL_BLOCKS.contains(&t) {
                    return String::new();
                }
            }
            if map.get("thought").and_then(|v| v.as_bool()) == Some(true) {
                return String::new();
            }
            if let Some(parts) = map.get("parts") {
                let sub = blocks_text(Some(parts));
                if !sub.trim().is_empty() {
                    return sub;
                }
            }
            if let Some(t) = map.get("text").and_then(|v| v.as_str()) {
                if !t.trim().is_empty() {
                    return t.to_string();
                }
            }
            if let Some(c) = map.get("content") {
                return blocks_text(Some(c));
            }
            String::new()
        }
        _ => String::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn make_session(
    path: &Path,
    agent: &str,
    sid: String,
    title: String,
    cwd: String,
    prompts: Vec<String>,
    asst: Vec<String>,
    start: Option<f64>,
    end: Option<f64>,
    msgs: usize,
    source_priority: u8,
) -> Option<RawSession> {
    let mut truncated_messages = 0;
    let mut bounded = |s: String| {
        let text = s.trim();
        if text.len() > MAX_MSG_CHARS && text.chars().nth(MAX_MSG_CHARS).is_some() {
            truncated_messages += 1;
            message_ends(text)
        } else if text.len() == s.len() {
            s
        } else {
            text.to_owned()
        }
    };
    let prompts: Vec<String> = prompts
        .into_iter()
        .map(&mut bounded)
        .filter(|s| !s.is_empty())
        .collect();
    let asst: Vec<String> = asst
        .into_iter()
        .map(bounded)
        .filter(|s| !s.is_empty())
        .collect();
    let title = truncate_chars(title.trim(), 512);
    if prompts.is_empty() && asst.is_empty() && title.is_empty() {
        return None;
    }
    let (mtime, size) = file_mtime_size(path);
    let s = start.unwrap_or(mtime);
    let e = end.unwrap_or(s).max(s);
    let id = if sid.is_empty() {
        path_derived_id(path, agent)
    } else {
        sid
    };
    Some(RawSession {
        id,
        title_src: if title.is_empty() {
            String::new()
        } else {
            "agent".to_string()
        },
        title,
        cwd,
        start: s,
        end: e,
        msgs,
        prompts,
        asst,
        agent: agent.to_string(),
        path: path.to_string_lossy().to_string(),
        bytes: size,
        source_priority,
        timeline: Vec::new(),
        truncated_messages,
        unsupported_messages: 0,
    })
}

fn update_range(start: &mut Option<f64>, end: &mut Option<f64>, ts: Option<f64>) {
    if let Some(t) = ts {
        *start = Some(start.map_or(t, |cur| cur.min(t)));
        *end = Some(end.map_or(t, |cur| cur.max(t)));
    }
}

fn checked_file_size(path: &Path, limit: u64) -> Result<u64> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("failed stat on {}", path.display()))?;
    if !meta.is_file() {
        bail!("refusing to parse non-regular file {}", path.display());
    }
    if meta.len() > limit {
        bail!(
            "source file {} exceeds size cap ({} > {} bytes)",
            path.display(),
            meta.len(),
            limit
        );
    }
    Ok(meta.len())
}

// Discovery is advisory: JSON and Aider files can grow after the stat.
fn read_document(path: &Path) -> Result<String> {
    let size = checked_file_size(path, MAX_JSON_BYTES)?;
    read_document_text(File::open(path)?, size)
        .with_context(|| format!("failed reading {}", path.display()))
}

fn read_document_text(input: impl Read, size: u64) -> Result<String> {
    let mut text = String::with_capacity(size as usize + 1);
    let n = input.take(MAX_JSON_BYTES + 1).read_to_string(&mut text)?;
    if n as u64 > MAX_JSON_BYTES {
        bail!("document exceeds size cap during read");
    }
    Ok(text)
}

fn read_json_checked(path: &Path) -> Result<Value> {
    let text = read_document(path)?;
    serde_json::from_str(&text).with_context(|| format!("invalid JSON in {}", path.display()))
}

#[derive(Debug)]
pub enum ParseOutcome {
    Sessions(Vec<RawSession>),
    Mixed(Vec<RawSession>, Vec<String>),
    Excluded(Vec<String>),
    Empty,
}

fn has_malformed_json_line(path: &Path) -> Result<bool> {
    let mut bad = false;
    for_each_lossy_line(path, |line| {
        if bad || line.trim().is_empty() {
            return;
        }
        if serde_json::from_str::<serde::de::IgnoredAny>(line).is_err() {
            bad = true;
        }
    })?;
    Ok(bad)
}

fn outcome_from_session(opt: Option<RawSession>) -> ParseOutcome {
    match opt {
        Some(s) => ParseOutcome::Sessions(vec![s]),
        None => ParseOutcome::Empty,
    }
}

// ---------------------------------------------------------------------------
// 1. Antigravity Native Adapter
// ---------------------------------------------------------------------------
pub fn parse_antigravity(path: &Path) -> Result<Option<RawSession>> {
    match parse_antigravity_outcome(path)? {
        ParseOutcome::Sessions(mut v) | ParseOutcome::Mixed(mut v, _) => Ok(v.pop()),
        ParseOutcome::Excluded(_) | ParseOutcome::Empty => Ok(None),
    }
}

fn parse_antigravity_outcome(path: &Path) -> Result<ParseOutcome> {
    let sid = path
        .ancestors()
        .nth(3)
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path_derived_id(path, "antigravity"));

    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut timeline = Vec::new();
    let mut start = None;
    let mut end = None;
    let mut non_empty_lines = 0usize;
    let mut valid_json_lines = 0usize;
    let mut bad_json_lines = 0usize;
    let mut workspace = antigravity::Workspace::default();

    for_each_lossy_line(path, |line| {
        if line.trim().is_empty() {
            return;
        }
        non_empty_lines += 1;
        if !line.contains("\"USER_INPUT\"")
            && !line.contains("\"PLANNER_RESPONSE\"")
            && !line.contains("\"workspace\"")
            && !line.contains("\"cwd\"")
        {
            return;
        }
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            bad_json_lines += 1;
            return;
        };
        valid_json_lines += 1;
        let Some(rtype) = rec.get("type").and_then(|v| v.as_str()) else {
            return;
        };
        if rec.get("cwd").is_some() || rec.get("workspace").is_some() {
            workspace.observe(line);
        }
        if !matches!(rtype, "USER_INPUT" | "PLANNER_RESPONSE") {
            return;
        }
        let ts = parse_ts(rec.get("created_at"));
        update_range(&mut start, &mut end, ts);

        let Some(content) = rec.get("content").and_then(|v| v.as_str()) else {
            return;
        };
        let extracted = if rtype == "USER_INPUT" {
            extract_antigravity_user_request(content)
        } else {
            content
        };
        let cleaned = clean_text(extracted);
        if cleaned.is_empty() || is_boilerplate(&cleaned) {
            return;
        }
        match rtype {
            "USER_INPUT" => {
                if prompts.last().map(|s: &String| s.as_str()) != Some(cleaned.as_str()) {
                    timeline.push(Turn::prompt(prompts.len(), ts));
                    prompts.push(cleaned);
                }
            }
            "PLANNER_RESPONSE" => {
                timeline.push(Turn::assistant(asst.len(), ts));
                asst.push(cleaned);
            }
            _ => {}
        }
    })?;

    if prompts.is_empty() && asst.is_empty() {
        if bad_json_lines > 0 {
            bail!(
                "incomplete or malformed JSONL in {} ({bad_json_lines} malformed line(s), 0 messages)",
                path.display()
            );
        }
        if non_empty_lines > 0 && valid_json_lines == 0 && has_malformed_json_line(path)? {
            bail!(
                "incomplete or malformed JSONL in {} (0 valid records)",
                path.display()
            );
        }
    }

    let session = make_session(
        path,
        "antigravity",
        sid,
        String::new(),
        if bad_json_lines == 0 {
            workspace.resolve()
        } else {
            String::new()
        },
        prompts,
        asst,
        start,
        end,
        timeline.len(),
        20,
    );
    Ok(outcome_from_session(
        session.map(|s| s.with_timeline(timeline)),
    ))
}

fn extract_antigravity_user_request(raw: &str) -> &str {
    if let Some(start) = raw.find("<USER_REQUEST>") {
        let rest = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = rest.find("</USER_REQUEST>") {
            let inner = rest[..end].trim();
            if !inner.is_empty() {
                return inner;
            }
        }
    }
    raw
}

// ---------------------------------------------------------------------------
// 2. Codex CLI / Desktop JSONL (turn-aware dedup of event_msg + response_item)
// ---------------------------------------------------------------------------
pub(crate) fn compressed_rollout(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.starts_with("rollout-") && s.ends_with(".jsonl.zst"))
}

// Codex repeats inline screenshots in compacted histories and tool results.
// Only remove a quoted image_url's base64 bytes on an otherwise oversized
// line. Count every decoded byte, including images, against the file limit.
fn trim_inline_images(line: &mut Vec<u8>, reader: &mut std::io::Take<impl BufRead>) -> Result<()> {
    static IMAGE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
        regex::bytes::Regex::new(
            r#""image_url"[ \t]*:[ \t]*"data:image/(?:png|jpeg|jpg|webp|gif);base64,"#,
        )
        .unwrap()
    });
    let mut kept = Vec::new();
    let mut start = 0;
    for prefix in IMAGE.find_iter(line) {
        let data = &line[prefix.end()..];
        let len = data.iter().take_while(|b| base64_byte(**b)).count();
        if len == 0 || (len < data.len() && data[len] != b'"') {
            continue;
        }
        kept.extend_from_slice(&line[start..prefix.end()]);
        start = prefix.end() + len;
        if start == line.len() {
            loop {
                let buf = reader.fill_buf()?;
                let skip = buf.iter().take_while(|b| base64_byte(**b)).count();
                let next = buf.get(skip).copied();
                reader.consume(skip);
                if reader.limit() == 0 {
                    bail!("source exceeds {MAX_JSONL_BYTES} bytes during read");
                }
                match next {
                    Some(b'"') => break,
                    None if skip > 0 => continue,
                    _ => bail!("invalid or incomplete Codex inline image"),
                }
            }
        }
    }
    if start == 0 {
        bail!("line exceeds {MAX_JSONL_LINE_BYTES} bytes");
    }
    kept.extend_from_slice(&line[start..]);
    *line = kept;
    Ok(())
}

fn base64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')
}

// Limit both the decoder window and decoded stream. Callers must consume
// the sentinel byte as an error; a truncated frame is never a valid EOF.
fn zstd_reader(input: impl Read, window: u32, limit: u64) -> Result<std::io::Take<impl BufRead>> {
    let mut decoder = zstd::Decoder::new(input)?;
    decoder.window_log_max(window)?;
    Ok(BufReader::new(decoder).take(limit + 1))
}

pub(crate) fn read_rollout_lines(
    path: &Path,
    input: impl Read,
    plain_limit: u64,
    mut cb: impl FnMut(&[u8]),
) -> Result<()> {
    if !compressed_rollout(path) {
        return read_bounded_lines(input, plain_limit, MAX_JSONL_LINE_BYTES, cb);
    }
    let mut reader = zstd_reader(input, 26, MAX_JSONL_BYTES)?;
    let mut line = Vec::new();
    loop {
        let room = MAX_JSONL_LINE_BYTES + 1 - line.len();
        let n = reader
            .by_ref()
            .take(room as u64)
            .read_until(b'\n', &mut line)?;
        if reader.limit() == 0 {
            bail!("source exceeds {MAX_JSONL_BYTES} bytes during read");
        }
        if line.len() > MAX_JSONL_LINE_BYTES {
            trim_inline_images(&mut line, &mut reader)?;
            if !line.ends_with(b"\n") {
                continue;
            }
        }
        if !line.is_empty() {
            cb(&line);
            line.clear();
        }
        if n == 0 {
            return Ok(());
        }
    }
}

pub fn parse_codex(path: &Path) -> Result<Option<RawSession>> {
    match parse_codex_outcome(path)? {
        ParseOutcome::Sessions(mut v) | ParseOutcome::Mixed(mut v, _) => Ok(v.pop()),
        ParseOutcome::Excluded(_) | ParseOutcome::Empty => Ok(None),
    }
}

/// Unknown marker types do not exclude a session at ingestion, but cannot
/// establish ownership when reviewing a proposed directory.
pub(crate) fn codex_subagent(source: Option<&str>, marker: Option<&Value>) -> Option<bool> {
    match marker {
        None => Some(source == Some("subagent")),
        Some(Value::Null) => Some(false),
        Some(Value::Bool(flag)) => Some(*flag),
        Some(Value::Object(_) | Value::String(_)) => Some(true),
        _ => None,
    }
}

fn internal_phase(phase: Option<&str>) -> bool {
    matches!(
        phase,
        Some("analysis" | "reasoning" | "thinking" | "tool" | "system" | "developer")
    )
}

fn parse_codex_outcome(path: &Path) -> Result<ParseOutcome> {
    Ok(parse_codex_log(path, None, None)?.outcome)
}

pub(crate) struct ParsedSource {
    pub outcome: ParseOutcome,
    pub cursor: Option<JsonlCursor>,
    pub reused: u64,
}

impl From<ParseOutcome> for ParsedSource {
    fn from(outcome: ParseOutcome) -> Self {
        Self {
            outcome,
            cursor: None,
            reused: 0,
        }
    }
}

/// A candidate cursor is useful only if its entire prefix still matches.
/// Both parsers must also prove that the bytes consumed belong to the same
/// snapshot as the secret scan, even when they fall back to a full parse.
struct JsonlInput<'a> {
    file: File,
    size: u64,
    hash: Sha256,
    reused: u64,
    prior: Option<crate::db::SourceRecordRow>,
    snapshot: Option<&'a JsonlCursor>,
}

impl<'a> JsonlInput<'a> {
    fn open(
        path: &Path,
        checkpoint: Option<(JsonlCursor, crate::db::SourceRecordRow)>,
        snapshot: Option<&'a JsonlCursor>,
    ) -> Result<Self> {
        let metadata = fs::symlink_metadata(path)?;
        let size = snapshot.map_or(metadata.len(), |s| s.offset);
        if !metadata.is_file() || size > MAX_JSONL_BYTES || metadata.len() < size {
            bail!("invalid JSONL log type or size ({size} bytes)");
        }
        let mut input = Self {
            file: File::open(path)?,
            size,
            hash: Sha256::new(),
            reused: 0,
            prior: None,
            snapshot,
        };
        if let Some((cursor, prior)) = checkpoint.filter(|(c, _)| c.offset > 0 && c.offset < size) {
            let mut writer = digest_io::IoWrapper(Sha256::new());
            let n = std::io::copy(&mut input.file.by_ref().take(cursor.offset), &mut writer)?;
            if n == cursor.offset
                && hex::encode(writer.0.clone().finalize()) == cursor.prefix_sha256
            {
                input.hash = writer.0;
                input.prior = Some(prior);
                input.reused = n;
            } else {
                input.file.rewind()?;
            }
        }
        Ok(input)
    }

    /// Only plain, newline-terminated snapshots may issue a cursor.
    fn read(
        mut self,
        packed_rollout: Option<&Path>,
        mut visit: impl FnMut(&[u8]),
    ) -> Result<Option<JsonlCursor>> {
        let remaining = self.size - self.reused;
        let file = self.file.take(remaining);
        if let Some(path) = packed_rollout {
            let mut empty = true;
            read_rollout_lines(path, file, remaining, |bytes| {
                empty = false;
                visit(bytes);
            })?;
            if empty {
                bail!("empty or malformed compressed Codex log");
            }
            return Ok(None);
        }
        let mut consumed = self.reused;
        let mut newline = false;
        read_bounded_lines(file, remaining, MAX_JSONL_LINE_BYTES, |bytes| {
            consumed += bytes.len() as u64;
            self.hash.update(bytes);
            newline = bytes.ends_with(b"\n");
            visit(bytes);
        })?;
        let prefix_sha256 = hex::encode(self.hash.finalize());
        if consumed != self.size
            || self
                .snapshot
                .is_some_and(|s| s.prefix_sha256 != prefix_sha256)
        {
            bail!("JSONL log changed after secret scan, retry on refresh");
        }
        Ok(newline.then_some(JsonlCursor {
            offset: self.size,
            prefix_sha256,
        }))
    }
}

/// Read the old bytes to verify their digest, but decode only the new events.
/// Appending resumes from sanitized arrays. The separate redaction pass
/// verifies the prefix and applies global context to both old and new text.
pub(crate) fn parse_codex_log(
    path: &Path,
    checkpoint: Option<(JsonlCursor, crate::db::SourceRecordRow)>,
    snapshot: Option<&JsonlCursor>,
) -> Result<ParsedSource> {
    parse_rollout(path, checkpoint, snapshot, |_, _| {})
}

// Scan compressed records before filtering any events, including tools and
// subagents. Keep only the parsed session, never the uncompressed log.
pub(crate) fn parse_rollout(
    path: &Path,
    checkpoint: Option<(JsonlCursor, crate::db::SourceRecordRow)>,
    snapshot: Option<&JsonlCursor>,
    mut observe: impl FnMut(&[u8], &str),
) -> Result<ParsedSource> {
    let packed = compressed_rollout(path);
    if packed && (checkpoint.is_some() || snapshot.is_some()) {
        bail!("compressed Codex logs cannot be resumed");
    }
    let input = JsonlInput::open(path, checkpoint, snapshot)?;
    parse_rollout_input(path, input, packed, &mut observe)
}

// The builder already checked the regular file and bounded its length.
// The observer and parser see the very same bytes, including ignored events.
pub(crate) fn parse_new_rollout(
    path: &Path,
    file: File,
    size: u64,
    observe: &mut dyn FnMut(&[u8], &str),
) -> Result<ParsedSource> {
    let input = JsonlInput {
        file,
        size,
        hash: Sha256::new(),
        reused: 0,
        prior: None,
        snapshot: None,
    };
    parse_rollout_input(path, input, false, observe)
}

fn parse_rollout_input(
    path: &Path,
    mut input: JsonlInput<'_>,
    packed: bool,
    observe: &mut dyn FnMut(&[u8], &str),
) -> Result<ParsedSource> {
    let reused = input.reused;
    // Resume state or the first session_meta normally supplies the identity.
    // Resolve the fallback path only for logs that actually need it.
    let mut sid = None;
    let mut cwd = String::new();
    let mut prompts: Vec<String> = Vec::new();
    let mut asst: Vec<String> = Vec::new();
    let mut start = None;
    let mut end = None;
    let mut msgs = 0usize;
    let mut timeline = Vec::new();
    let mut seen_meta = false;
    let mut is_subagent = false;
    // Tracks whether the current turn already recorded a user prompt via `event_msg` before any assistant reply
    let mut last_event_prompt_pending: Option<String> = None;
    let mut non_empty_lines = 0usize;
    let mut valid_json_lines = 0usize;
    let mut bad_json_lines = 0usize;

    if let Some(prior) = input.prior.take() {
        sid = Some(prior.native_id);
        cwd = prior.cwd;
        prompts = prior.prompts;
        asst = prior.asst;
        timeline = prior.timeline;
        msgs = prior.msgs;
        start = Some(prior.start);
        end = Some(prior.end);
        seen_meta = true;
    }
    let cursor = input.read(packed.then_some(path), |bytes| {
        let decoded = String::from_utf8_lossy(bytes);
        // Both passes need the same lossy view. Observe even ignored and
        // malformed records before trimming or filtering anything.
        observe(bytes, &decoded);
        let line = decoded.trim_end_matches(['\r', '\n']);
        if is_subagent || line.trim().is_empty() {
            return;
        }
        non_empty_lines += 1;
        if !line.contains("\"response_item\"")
            && !line.contains("\"session_meta\"")
            && !line.contains("\"user_message\"")
        {
            if packed && serde_json::from_str::<serde::de::IgnoredAny>(line).is_err() {
                bad_json_lines += 1;
            }
            return;
        }
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            bad_json_lines += 1;
            return;
        };
        valid_json_lines += 1;
        let ts = parse_ts(rec.get("timestamp"));
        update_range(&mut start, &mut end, ts);
        let t = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let Some(p) = rec.get("payload").and_then(|v| v.as_object()) else {
            return;
        };
        match t {
            "session_meta" => {
                if !seen_meta {
                    seen_meta = true;
                    // A fork shares its parent's session_id, while id identifies
                    // the owning thread. Never suppress the parent for a child log.
                    let field =
                        |key: &str| p.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
                    let subagent = codex_subagent(
                        field("source"),
                        p.get("source").and_then(|v| v.get("subagent")),
                    ) == Some(true);
                    if let Some(id) = field("id")
                        .or_else(|| field("session_id"))
                        .filter(|id| !subagent || Some(*id) != field("parent_thread_id"))
                    {
                        sid = Some(id.to_owned());
                    }
                    if subagent {
                        is_subagent = true;
                        return;
                    }
                    if let Some(c) = p.get("cwd").and_then(|v| v.as_str()) {
                        if !c.is_empty() {
                            cwd = c.to_string();
                        }
                    }
                }
            }
            "event_msg" if p.get("type").and_then(|v| v.as_str()) == Some("user_message") => {
                if let Some(txt) = p
                    .get("message")
                    .or_else(|| p.get("text"))
                    .and_then(|v| v.as_str())
                {
                    let cleaned = clean_text(txt);
                    let trimmed = cleaned.trim();
                    if !trimmed.is_empty() && !is_boilerplate(trimmed) {
                        timeline.push(Turn::prompt(prompts.len(), ts));
                        prompts.push(trimmed.to_string());
                        last_event_prompt_pending = Some(trimmed.to_string());
                        msgs += 1;
                    }
                }
            }
            "response_item" if p.get("type").and_then(|v| v.as_str()) == Some("message") => {
                let role = p
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if (role != "user" && role != "assistant")
                    || internal_phase(p.get("phase").and_then(Value::as_str))
                    || p.get("thought") == Some(&Value::Bool(true))
                {
                    return;
                }
                let content = p.get("content");
                let cleaned = match content.and_then(Value::as_str) {
                    Some(text) => clean_text(text),
                    None => clean_text(&blocks_text(content)),
                };
                let trimmed = cleaned.trim();
                if trimmed.is_empty() || is_boilerplate(trimmed) {
                    return;
                }
                if role == "user" {
                    // Deduplicate ONLY against an immediately preceding event_msg in the same turn
                    // (including when response_item wraps context around event_msg).
                    let is_dup = last_event_prompt_pending.as_deref().is_some_and(|prev| {
                        prev == trimmed || trimmed.contains(prev) || prev.contains(trimmed)
                    });
                    if !is_dup {
                        timeline.push(Turn::prompt(prompts.len(), ts));
                        prompts.push(trimmed.to_string());
                        msgs += 1;
                    }
                    last_event_prompt_pending = None;
                } else {
                    last_event_prompt_pending = None;
                    timeline.push(
                        Turn::assistant(asst.len(), ts)
                            .with_phase(p.get("phase").and_then(Value::as_str)),
                    );
                    asst.push(if trimmed.len() == cleaned.len() {
                        cleaned
                    } else {
                        trimmed.to_owned()
                    });
                    msgs += 1;
                }
            }
            _ => {}
        }
    })?;

    if packed && bad_json_lines != 0 {
        bail!("empty or malformed compressed Codex log");
    }
    let sid = sid.unwrap_or_else(|| {
        let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if let Some(m) = UUID_RE.captures(fname).and_then(|c| c.get(1)) {
            m.as_str().to_owned()
        } else if packed {
            path_derived_id(&path.with_extension(""), "codex")
        } else {
            path_derived_id(path, "codex")
        }
    });
    if is_subagent {
        return Ok(ParseOutcome::Excluded(vec![format!("codex:{sid}")]).into());
    }

    if prompts.is_empty() && asst.is_empty() {
        if bad_json_lines > 0 {
            bail!(
                "incomplete or malformed JSONL in {} ({bad_json_lines} malformed line(s), 0 messages)",
                path.display()
            );
        }
        if !packed && non_empty_lines > 0 && valid_json_lines == 0 && has_malformed_json_line(path)?
        {
            bail!(
                "incomplete or malformed JSONL in {} (0 valid records)",
                path.display()
            );
        }
    }

    let can_resume =
        seen_meta && start.is_some() && bad_json_lines == 0 && last_event_prompt_pending.is_none();
    let session = make_session(
        path,
        "codex",
        sid,
        String::new(),
        cwd,
        prompts,
        asst,
        start,
        end,
        msgs,
        20,
    )
    .map(|s| s.with_timeline(timeline));
    let cursor = cursor
        .filter(|_| can_resume && session.as_ref().is_some_and(|s| s.truncated_messages == 0));
    Ok(ParsedSource {
        outcome: outcome_from_session(session),
        cursor,
        reused,
    })
}

// ---------------------------------------------------------------------------
// 3. Codex Desktop Live SQLite
// ---------------------------------------------------------------------------
fn open_sqlite_readonly_busy(path: &Path) -> Result<Connection> {
    // Companions such as sqlite/codex.db are not sized by discovery.
    checked_file_size(path, MAX_SQLITE_BYTES)?;
    let con = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open SQLite DB {}", path.display()))?;
    con.execute_batch(
        "PRAGMA busy_timeout = 2000; PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;",
    )?;
    Ok(con)
}

fn value_ref_to_string(v: ValueRef<'_>) -> Option<String> {
    match v {
        ValueRef::Text(b) => Some(String::from_utf8_lossy(b).into_owned()),
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Real(f) => Some(f.to_string()),
        _ => None,
    }
}

fn value_ref_to_f64(v: ValueRef<'_>) -> Option<f64> {
    match v {
        ValueRef::Real(f) => normalize_epoch(f),
        ValueRef::Integer(i) => normalize_epoch(i as f64),
        ValueRef::Text(b) => {
            let s = String::from_utf8_lossy(b);
            let val = Value::String(s.into_owned());
            parse_ts(Some(&val))
        }
        _ => None,
    }
}

mod codex_db;
pub use codex_db::{codex_state_available, parse_codex_db};

pub(crate) fn is_codex_history(path: &Path) -> bool {
    sqlite_file(path)
        && path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.contains("thread_history"))
}

// ---------------------------------------------------------------------------
// 4. Claude Code JSONL
// ---------------------------------------------------------------------------
pub fn parse_claude(path: &Path) -> Result<Option<RawSession>> {
    match parse_claude_outcome(path)? {
        ParseOutcome::Sessions(mut v) | ParseOutcome::Mixed(mut v, _) => Ok(v.pop()),
        ParseOutcome::Excluded(_) | ParseOutcome::Empty => Ok(None),
    }
}

fn parse_claude_outcome(path: &Path) -> Result<ParseOutcome> {
    Ok(parse_claude_log(path, None, None, &mut false)?.outcome)
}

pub(crate) fn parse_claude_log(
    path: &Path,
    checkpoint: Option<(JsonlCursor, crate::db::SourceRecordRow)>,
    snapshot: Option<&JsonlCursor>,
    saw_sidechain: &mut bool,
) -> Result<ParsedSource> {
    let mut input = JsonlInput::open(path, checkpoint, snapshot)?;
    let reused = input.reused;
    let mut sid = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path_derived_id(path, "claude"));
    let mut title = String::new();
    let mut cwd = String::new();
    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut timeline = Vec::new();
    let mut start = None;
    let mut end = None;
    let mut bad_json_lines = 0usize;

    if let Some(prior) = input.prior.take() {
        sid = prior.native_id;
        title = prior.title;
        cwd = prior.cwd;
        prompts = prior.prompts;
        asst = prior.asst;
        timeline = prior.timeline;
        start = Some(prior.start);
        end = Some(prior.end);
    }
    let cursor = input.read(None, |bytes| {
        let decoded = String::from_utf8_lossy(bytes);
        let line = decoded.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            return;
        }
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            bad_json_lines += 1;
            return;
        };
        let ts = parse_ts(rec.get("timestamp"));
        update_range(&mut start, &mut end, ts);
        if let Some(s) = rec.get("sessionId").and_then(|v| v.as_str()) {
            if !s.is_empty() {
                sid = s.to_string();
            }
        }
        if let Some(c) = rec.get("cwd").and_then(|v| v.as_str()) {
            if !c.is_empty() {
                cwd = c.to_string();
            }
        }
        let t = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if t == "summary" {
            if title.is_empty() {
                if let Some(s) = rec.get("summary").and_then(|v| v.as_str()) {
                    title = s.to_string();
                }
            }
            return;
        }
        if t != "user" && t != "assistant" {
            return;
        }
        if rec
            .get("isSidechain")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            *saw_sidechain = true;
            return;
        }
        let Some(msg) = rec.get("message").and_then(|v| v.as_object()) else {
            return;
        };
        let role = msg
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or(t)
            .to_ascii_lowercase();
        if role != "user" && role != "assistant" {
            return;
        }
        let txt = blocks_text(msg.get("content"));
        if txt.trim().is_empty() || is_boilerplate(&txt) {
            return;
        }
        if role == "user" {
            timeline.push(Turn::prompt(prompts.len(), ts));
            prompts.push(txt);
        } else {
            timeline.push(Turn::assistant(asst.len(), ts));
            asst.push(txt);
        }
    })?;

    if prompts.is_empty() && asst.is_empty() && bad_json_lines > 0 {
        bail!(
            "incomplete or malformed JSONL in {} ({bad_json_lines} malformed line(s), 0 messages)",
            path.display()
        );
    }

    // The first nonempty summary wins, even a whitespace-only value
    // that make_session trims to empty. Such a prefix would lose that fact.
    let can_resume =
        start.is_some() && bad_json_lines == 0 && (title.is_empty() || !title.trim().is_empty());
    let session = make_session(
        path,
        "claude",
        sid,
        title,
        cwd,
        prompts,
        asst,
        start,
        end,
        timeline.len(),
        20,
    );
    let cursor = cursor
        .filter(|_| can_resume && session.as_ref().is_some_and(|s| s.truncated_messages == 0));
    Ok(ParsedSource {
        outcome: outcome_from_session(session.map(|s| s.with_timeline(timeline))),
        cursor,
        reused,
    })
}

// ---------------------------------------------------------------------------
// 5. Gemini CLI / Qwen Code / iFlow CLI JSON (supports content.parts arrays!)
// ---------------------------------------------------------------------------
pub fn parse_gemini(path: &Path, agent: &str) -> Result<Option<RawSession>> {
    let obj = read_json_checked(path)?;
    let Some(msgs_arr) = obj
        .get("messages")
        .or_else(|| obj.get("history"))
        .and_then(|v| v.as_array())
    else {
        return Ok(None);
    };
    let sid = obj
        .get("sessionId")
        .or_else(|| obj.get("session_id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path_derived_id(path, agent));
    let base = parse_ts(obj.get("startTime")).or_else(|| parse_ts(obj.get("start_time")));
    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut timeline = Vec::new();
    let mut start = base;
    let mut end = base;

    for m in msgs_arr {
        let Some(map) = m.as_object() else { continue };
        let role = map
            .get("type")
            .or_else(|| map.get("role"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let ts = parse_ts(map.get("timestamp"));
        update_range(&mut start, &mut end, ts.or(base));
        let mut txt = blocks_text(map.get("content"));
        if txt.trim().is_empty() {
            txt = blocks_text(map.get("parts").or_else(|| map.get("text")));
        }
        if txt.trim().is_empty() || is_boilerplate(&txt) {
            continue;
        }
        match role.as_str() {
            "user" | "human" => {
                timeline.push(Turn::prompt(prompts.len(), ts));
                prompts.push(txt);
            }
            "gemini" | "model" | "assistant" => {
                timeline.push(Turn::assistant(asst.len(), ts));
                asst.push(txt);
            }
            _ => {}
        }
    }

    Ok(make_session(
        path,
        agent,
        sid,
        String::new(),
        String::new(),
        prompts,
        asst,
        start,
        end,
        timeline.len(),
        15,
    )
    .map(|s| s.with_timeline(timeline)))
}

// ---------------------------------------------------------------------------
// 6. WorkBuddy / CodeBuddy JSONL + workbuddy.db Catalog Enrichment
// ---------------------------------------------------------------------------
fn find_workbuddy_db(jsonl_path: &Path) -> Option<PathBuf> {
    for anc in jsonl_path.ancestors().skip(1).take(4) {
        let cand = anc.join("workbuddy.db");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Read `(custom_title, title, cwd)` for a WorkBuddy session from `~/.workbuddy/workbuddy.db`
/// (read-only + busy_timeout) so renamed & UI-titled sessions get exact WorkBuddy Desktop titles!
fn workbuddy_catalog_lookup(jsonl_path: &Path, sid: &str) -> Option<(String, String, String)> {
    let db_path = find_workbuddy_db(jsonl_path)?;
    let con = open_sqlite_readonly_busy(&db_path).ok()?;
    let mut stmt = con
        .prepare("SELECT custom_title, title, cwd FROM sessions WHERE id = ?1 LIMIT 1")
        .ok()?;
    let mut rows = stmt.query(rusqlite::params![sid]).ok()?;
    let row = rows.next().ok()??;
    let custom_title = row
        .get_ref(0)
        .ok()
        .and_then(value_ref_to_string)
        .unwrap_or_default()
        .trim()
        .to_string();
    let db_title = row
        .get_ref(1)
        .ok()
        .and_then(value_ref_to_string)
        .unwrap_or_default()
        .trim()
        .to_string();
    let db_cwd = row
        .get_ref(2)
        .ok()
        .and_then(value_ref_to_string)
        .unwrap_or_default()
        .trim()
        .to_string();
    Some((custom_title, db_title, db_cwd))
}

pub fn parse_workbuddy(path: &Path) -> Result<Option<RawSession>> {
    match parse_workbuddy_outcome(path)? {
        ParseOutcome::Sessions(mut v) | ParseOutcome::Mixed(mut v, _) => Ok(v.pop()),
        ParseOutcome::Excluded(_) | ParseOutcome::Empty => Ok(None),
    }
}

fn parse_workbuddy_outcome(path: &Path) -> Result<ParseOutcome> {
    let mut sid = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path_derived_id(path, "workbuddy"));
    let mut title = String::new();
    let mut cwd = String::new();
    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut timeline = Vec::new();
    let mut start = None;
    let mut end = None;
    let mut bad_json_lines = 0usize;

    for_each_lossy_line(path, |line| {
        if line.trim().is_empty() {
            return;
        }
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            bad_json_lines += 1;
            return;
        };
        let ts = parse_ts(rec.get("timestamp").or_else(|| rec.get("__timestamp")));
        update_range(&mut start, &mut end, ts);
        if let Some(s) = rec
            .get("sessionId")
            .or_else(|| rec.get("session_id"))
            .and_then(|v| v.as_str())
        {
            if !s.is_empty() {
                sid = s.to_string();
            }
        }
        if let Some(c) = rec.get("cwd").and_then(|v| v.as_str()) {
            if !c.is_empty() && c != "/" {
                cwd = c.to_string();
            }
        }
        let t = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if t == "ai-title" {
            if let Some(v) = rec.get("aiTitle").and_then(|v| v.as_str()) {
                if !v.trim().is_empty() {
                    title = v.trim().to_string();
                }
            }
            return;
        }
        if t == "session-meta" {
            if let Some(c) = rec
                .get("meta")
                .and_then(|m| m.get("cwd"))
                .and_then(|v| v.as_str())
            {
                if !c.is_empty() {
                    cwd = c.to_string();
                }
            }
            return;
        }
        if t == "message" {
            let role = rec
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if role != "user" && role != "assistant" {
                return;
            }
            let txt = blocks_text(rec.get("content").or_else(|| rec.get("text")));
            if txt.trim().is_empty() || is_boilerplate(&txt) {
                return;
            }
            if role == "user" {
                timeline.push(Turn::prompt(prompts.len(), ts));
                prompts.push(txt);
            } else {
                timeline.push(Turn::assistant(asst.len(), ts));
                asst.push(txt);
            }
            return;
        }
        // Claude-Code-compatible schema used by newer CodeBuddy CLI transcripts
        if t == "user" || t == "assistant" {
            if rec
                .get("isSidechain")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                return;
            }
            if let Some(msg) = rec.get("message").and_then(|v| v.as_object()) {
                let role = msg
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or(t)
                    .to_ascii_lowercase();
                if role != "user" && role != "assistant" {
                    return;
                }
                let txt = blocks_text(msg.get("content"));
                if txt.trim().is_empty() || is_boilerplate(&txt) {
                    return;
                }
                if role == "user" {
                    timeline.push(Turn::prompt(prompts.len(), ts));
                    prompts.push(txt);
                } else {
                    timeline.push(Turn::assistant(asst.len(), ts));
                    asst.push(txt);
                }
            }
        }
    })?;

    if prompts.is_empty() && asst.is_empty() && bad_json_lines > 0 {
        bail!(
            "incomplete or malformed JSONL in {} ({bad_json_lines} malformed line(s), 0 messages)",
            path.display()
        );
    }

    // Enrich title & cwd from `~/.workbuddy/workbuddy.db` when present:
    // user-edited `custom_title` takes highest priority, otherwise fall back to `ai-title` -> DB `title`.
    if let Some((custom_title, db_title, db_cwd)) = workbuddy_catalog_lookup(path, &sid) {
        if !custom_title.is_empty() {
            title = custom_title;
        } else if title.is_empty() && !db_title.is_empty() {
            title = db_title;
        }
        if cwd.is_empty() && !db_cwd.is_empty() {
            cwd = db_cwd;
        }
    }

    let session = make_session(
        path,
        "workbuddy",
        sid,
        title,
        cwd,
        prompts,
        asst,
        start,
        end,
        timeline.len(),
        15,
    );
    Ok(outcome_from_session(
        session.map(|s| s.with_timeline(timeline)),
    ))
}

// ---------------------------------------------------------------------------
// 7. GitHub Copilot Chat (filters non-text inlineReference / toolInvocation items)
// ---------------------------------------------------------------------------
pub fn parse_copilot(path: &Path) -> Result<Option<RawSession>> {
    let obj = read_json_checked(path)?;
    let Some(reqs) = obj.get("requests").and_then(|v| v.as_array()) else {
        return Ok(None);
    };
    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut timeline = Vec::new();
    let mut start = None;
    let mut end = None;

    for r in reqs {
        let Some(map) = r.as_object() else { continue };
        let ts = parse_ts(map.get("timestamp")).or_else(|| parse_ts(map.get("creationDate")));
        update_range(&mut start, &mut end, ts);
        if let Some(text) = map
            .get("message")
            .and_then(|m| m.get("text"))
            .and_then(|v| v.as_str())
        {
            if !text.trim().is_empty() && !is_boilerplate(text) {
                timeline.push(Turn::prompt(prompts.len(), ts));
                prompts.push(text.to_string());
            }
        }
        if let Some(resp) = map.get("response").and_then(|v| v.as_array()) {
            let mut buf = Vec::new();
            for item in resp {
                if let Some(kind) = item.get("kind").and_then(|x| x.as_str()) {
                    if COPILOT_SKIP_KINDS.contains(&kind) {
                        continue;
                    }
                }
                if let Some(v) = item.get("value").and_then(|x| x.as_str()) {
                    if !v.trim().is_empty() {
                        buf.push(v.to_string());
                    }
                } else {
                    let t = blocks_text(item.get("content"));
                    if !t.trim().is_empty() {
                        buf.push(t);
                    }
                }
            }
            if !buf.is_empty() {
                timeline.push(Turn::assistant(asst.len(), None));
                asst.push(buf.join("\n"));
            }
        }
    }

    let title = obj
        .get("customTitle")
        .or_else(|| obj.get("title"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let sid = obj
        .get("sessionId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path_derived_id(path, "copilot"));
    Ok(make_session(
        path,
        "copilot",
        sid,
        title,
        String::new(),
        prompts,
        asst,
        start,
        end,
        timeline.len(),
        15,
    )
    .map(|s| s.with_timeline(timeline)))
}

// ---------------------------------------------------------------------------
// 8. ChatGPT Export (follows `current_node` + skips thoughts/code/sonic_webpage noise)
// ---------------------------------------------------------------------------
fn parse_chatgpt_conv(conv: &Value, path: &Path) -> Option<RawSession> {
    let mapping = conv.get("mapping")?.as_object()?;

    let current = conv
        .get("current_node")
        .and_then(Value::as_str)
        .filter(|id| mapping.contains_key(*id));
    let nodes = if let Some(cur_id) = current {
        let mut chain = Vec::new();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut cursor = Some(cur_id);
        while let Some(id) = cursor {
            if !visited.insert(id) {
                break;
            }
            if let Some(node) = mapping.get(id) {
                chain.push(node);
                cursor = node.get("parent").and_then(|v| v.as_str());
            } else {
                break;
            }
        }
        chain.reverse();
        chain
    } else {
        sorted_mapping_nodes(mapping)
    };

    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut timeline = Vec::new();
    let mut start = None;
    let mut end = None;

    for node in nodes {
        let Some(m) = node.get("message") else {
            continue;
        };
        let role = m
            .get("author")
            .and_then(|a| a.get("role"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if role != "user" && role != "assistant" {
            continue;
        }
        let c = m.get("content");
        if let Some(ct) = c
            .and_then(|x| x.get("content_type"))
            .and_then(|v| v.as_str())
        {
            if CHATGPT_SKIP_CONTENT_TYPES.contains(&ct) {
                continue;
            }
        }
        let txt = if let Some(parts) = c.and_then(|x| x.get("parts")).and_then(|p| p.as_array()) {
            parts
                .iter()
                .filter_map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            blocks_text(c)
        };
        if txt.trim().is_empty() || is_boilerplate(&txt) {
            continue;
        }
        let ts = parse_ts(m.get("create_time"));
        update_range(&mut start, &mut end, ts);
        if role == "user" {
            timeline.push(Turn::prompt(prompts.len(), ts));
            prompts.push(txt);
        } else {
            timeline.push(Turn::assistant(asst.len(), ts));
            asst.push(txt);
        }
    }

    // A mapping's key order is not evidence of conversation order.
    let n = timeline.len();
    if current.is_none()
        && (timeline.iter().any(|m| m.ts.is_none())
            || timeline.windows(2).any(|pair| pair[0].ts == pair[1].ts))
    {
        timeline.clear();
    }
    let title = conv
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let sid = conv
        .get("id")
        .or_else(|| conv.get("conversation_id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path_derived_id(path, "chatgpt"));
    make_session(
        path,
        "chatgpt",
        sid,
        title,
        String::new(),
        prompts,
        asst,
        start,
        end,
        n,
        15,
    )
    .map(|s| s.with_timeline(timeline))
}

fn sorted_mapping_nodes(mapping: &serde_json::Map<String, Value>) -> Vec<&Value> {
    let mut nodes: Vec<&Value> = mapping.values().collect();
    nodes.sort_by(|a, b| {
        let ta = parse_ts(a.get("message").and_then(|m| m.get("create_time"))).unwrap_or(0.0);
        let tb = parse_ts(b.get("message").and_then(|m| m.get("create_time"))).unwrap_or(0.0);
        ta.partial_cmp(&tb).unwrap_or(std::cmp::Ordering::Equal)
    });
    nodes
}

pub fn parse_chatgpt_many(path: &Path) -> Result<Vec<RawSession>> {
    let obj = read_json_checked(path)?;
    Ok(match obj {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|c| parse_chatgpt_conv(c, path))
            .collect(),
        Value::Object(_) => parse_chatgpt_conv(&obj, path).into_iter().collect(),
        _ => Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// 9. Claude Web Export
// ---------------------------------------------------------------------------
fn parse_claude_web_conv(conv: &Value, path: &Path) -> Option<RawSession> {
    let msgs = conv.get("chat_messages")?.as_array()?;
    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut timeline = Vec::new();
    let mut start = parse_ts(conv.get("created_at"));
    let mut end = parse_ts(conv.get("updated_at")).or(start);

    for m in msgs {
        let sender = m
            .get("sender")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let txt = m
            .get("text")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| blocks_text(m.get("content")));
        if txt.trim().is_empty() || is_boilerplate(&txt) {
            continue;
        }
        let ts = parse_ts(m.get("created_at"));
        update_range(&mut start, &mut end, ts);
        match sender.as_str() {
            "human" | "user" => {
                timeline.push(Turn::prompt(prompts.len(), ts));
                prompts.push(txt);
            }
            "assistant" => {
                timeline.push(Turn::assistant(asst.len(), ts));
                asst.push(txt);
            }
            _ => {}
        }
    }
    let title = conv
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let sid = conv
        .get("uuid")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path_derived_id(path, "claude_web"));
    make_session(
        path,
        "claude_web",
        sid,
        title,
        String::new(),
        prompts,
        asst,
        start,
        end,
        timeline.len(),
        15,
    )
    .map(|s| s.with_timeline(timeline))
}

pub fn parse_claude_web_many(path: &Path) -> Result<Vec<RawSession>> {
    let obj = read_json_checked(path)?;
    Ok(match obj {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|c| parse_claude_web_conv(c, path))
            .collect(),
        Value::Object(_) => parse_claude_web_conv(&obj, path).into_iter().collect(),
        _ => Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// 10. aider Markdown (supports both `#### prompt` & `#### ####` + parses started-at timestamp)
// ---------------------------------------------------------------------------
fn is_aider_header(text: &str) -> bool {
    let head: String = text.chars().take(400).collect();
    head.to_ascii_lowercase().contains("aider chat started")
}

pub fn parse_aider_md(path: &Path) -> Result<Option<RawSession>> {
    let text = read_document(path)?;
    if !is_aider_header(&text) {
        return Ok(None);
    }
    let parsed_start = AIDER_STARTED_RE
        .captures(&text)
        .and_then(|c| c.get(1))
        .and_then(|m| parse_ts(Some(&Value::String(m.as_str().to_string()))));

    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut timeline = Vec::new();
    let mut cur: Option<String> = None;
    let mut buf: Vec<String> = Vec::new();
    let mut awaiting_prompt = false;
    let mut in_fence = false;

    let mut flush = |cur: &mut Option<String>, buf: &mut Vec<String>| {
        if let Some(q) = cur.take() {
            let body = buf.join("\n").trim().to_string();
            buf.clear();
            if !q.trim().is_empty() && !q.trim_start().starts_with('/') {
                timeline.push(Turn::prompt(prompts.len(), None));
                prompts.push(q.trim().to_string());
                if !body.is_empty() {
                    timeline.push(Turn::assistant(asst.len(), None));
                    asst.push(body);
                }
            }
        }
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        }
        if !in_fence {
            if trimmed == "#### ####" {
                flush(&mut cur, &mut buf);
                awaiting_prompt = true;
                continue;
            }
            if awaiting_prompt {
                if !trimmed.is_empty() {
                    cur = Some(trimmed.to_string());
                    awaiting_prompt = false;
                }
                continue;
            }
            if let Some(cap) = AIDER_HDR_RE.captures(line) {
                let rest = cap.get(1).map(|m| m.as_str().trim()).unwrap_or("");
                if !rest.is_empty() && rest != "####" {
                    flush(&mut cur, &mut buf);
                    cur = Some(rest.to_string());
                    continue;
                }
            }
        }
        if cur.is_some() {
            buf.push(line.to_string());
        }
    }
    flush(&mut cur, &mut buf);
    if prompts.is_empty() {
        return Ok(None);
    }
    let (mtime, _) = file_mtime_size(path);
    let ts_start = parsed_start.unwrap_or(mtime);
    let ts_end = mtime.max(ts_start);
    let cwd = path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok(make_session(
        path,
        "aider",
        path_derived_id(path, "aider"),
        String::new(),
        cwd,
        prompts,
        asst,
        Some(ts_start),
        Some(ts_end),
        timeline.len(),
        15,
    )
    .map(|s| s.with_timeline(timeline)))
}

// ---------------------------------------------------------------------------
// 11. Continue / Cline / Roo Code (single-pass read; root-hashed Cline IDs)
// ---------------------------------------------------------------------------
pub fn parse_continue(path: &Path) -> Result<Option<RawSession>> {
    let obj = read_json_checked(path)?;
    let Some(mut got) = parse_generic_from_value(path, &obj) else {
        return Ok(None);
    };
    got.agent = "continue".to_string();
    got.source_priority = 15;
    if got.title.is_empty() {
        if let Some(t) = obj.get("title").and_then(|v| v.as_str()) {
            got.title = t.trim().to_string();
            if !got.title.is_empty() {
                got.title_src = "agent".to_string();
            }
        }
    }
    if let Some(id) = obj
        .get("sessionId")
        .or_else(|| obj.get("id"))
        .and_then(|v| v.as_str())
    {
        if !id.is_empty() {
            got.id = id.to_string();
        }
    }
    Ok(Some(got))
}

pub fn parse_cline(path: &Path) -> Result<Option<RawSession>> {
    let Some(mut got) = parse_generic(path)? else {
        return Ok(None);
    };
    got.agent = "cline".to_string();
    got.source_priority = 15;
    if let Some(parent) = path.parent() {
        if let Some(parent_name) = parent.file_name().and_then(|s| s.to_str()) {
            if !parent_name.is_empty() {
                // Mix short hash of ancestor root so identical task timestamps across VS Code / Cursor never collide!
                let root_str = parent
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let mut h = Sha256::new();
                h.update(root_str.as_bytes());
                let digest = hex::encode(h.finalize());
                got.id = format!("{parent_name}-{}", &digest[..6]);
            }
        }
    }
    Ok(Some(got))
}

// ---------------------------------------------------------------------------
// 12. OpenCode directory storage (handles both flat `<sid>/*.json` & nested `<sid>/message/*.json`)
// ---------------------------------------------------------------------------
fn opencode_json_files(root: &Path, depth: usize) -> impl Iterator<Item = PathBuf> {
    WalkDir::new(root)
        .max_depth(depth)
        .into_iter()
        .flatten()
        .filter(|e| {
            e.file_type().is_file() && e.path().extension().is_some_and(|ext| ext == "json")
        })
        .map(|e| e.into_path())
}

fn opencode_subdirs(root: &Path) -> Result<Vec<PathBuf>> {
    let rd = fs::read_dir(root).with_context(|| format!("read_dir {}", root.display()))?;
    let mut dirs = Vec::new();
    for entry in rd {
        let path = entry?.path();
        if path.is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn opencode_messages(dir: &Path) -> impl Iterator<Item = PathBuf> {
    let nested = dir.join("message");
    let root = if nested.is_dir() { &nested } else { dir };
    opencode_json_files(root, 2).filter(|p| {
        p.parent()
            .and_then(Path::file_name)
            .is_none_or(|name| name != "info")
    })
}

// The entire message directory is one cache entry. Reject it as a unit
// instead of replacing a complete transcript with the remaining members.
fn opencode_within_limits(
    root: &Path,
    explicit: bool,
    skipped: &mut Vec<SkippedSourceFile>,
) -> bool {
    let Ok(dirs) = opencode_subdirs(&root.join("message")) else {
        // Let the parser report the directory error and retain the prior archive.
        return true;
    };
    let titles = opencode_json_files(&root.join("session"), 3);
    let members = dirs
        .iter()
        .flat_map(|dir| opencode_json_files(&dir.join("info"), 1).chain(opencode_messages(dir)));
    let mut valid = true;
    for path in titles.chain(members) {
        valid &= check_size_cap(&path, "opencode", explicit, skipped);
    }
    valid
}

// Preserve tolerance for unrelated/malformed JSON, but never swallow a
// file access or size failure (including growth after discovery).
fn read_opencode_json(path: &Path) -> Result<Option<Value>> {
    Ok(serde_json::from_str(&read_document(path)?).ok())
}

pub fn parse_opencode_dir(root: &Path) -> Result<Vec<RawSession>> {
    let mut out = Vec::new();
    if !root.is_dir() {
        return Ok(out);
    }
    let mut titles: HashMap<String, String> = HashMap::new();
    if let Some(sess_root) = root.parent().map(|p| p.join("session")) {
        for file in opencode_json_files(&sess_root, 3) {
            if let Some(o) = read_opencode_json(&file)? {
                if let (Some(id), Some(title)) = (
                    o.get("id").and_then(|v| v.as_str()),
                    o.get("title").and_then(|v| v.as_str()),
                ) {
                    titles.insert(id.to_string(), title.to_string());
                }
            }
        }
    }

    for sd in opencode_subdirs(root)? {
        let sid = sd
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("opencode")
            .to_string();

        // Check nested `info/<sid>.json` for session title too
        if !titles.contains_key(&sid) {
            for file in opencode_json_files(&sd.join("info"), 1) {
                if let Some(o) = read_opencode_json(&file)? {
                    if let Some(t) = o.get("title").and_then(|v| v.as_str()) {
                        if !t.trim().is_empty() {
                            titles.insert(sid.clone(), t.trim().to_string());
                            break;
                        }
                    }
                }
            }
        }

        let mut msg_files: Vec<_> = opencode_messages(&sd).collect();
        msg_files.sort();

        let mut messages = Vec::new();
        let mut start = None;
        let mut end = None;
        let mut cwd = String::new();

        for f in msg_files {
            let Some(o) = read_opencode_json(&f)? else {
                continue;
            };
            let role = o
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if role != "user" && role != "assistant" {
                continue;
            }
            let mut txt = if let Some(parts) = o.get("parts").and_then(|v| v.as_array()) {
                parts
                    .iter()
                    .filter(|p| p.get("type").and_then(|v| v.as_str()) == Some("text"))
                    .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                String::new()
            };
            if txt.trim().is_empty() {
                txt = blocks_text(o.get("content"));
            }
            if txt.trim().is_empty() || is_boilerplate(&txt) {
                continue;
            }
            let ts = parse_ts(o.get("time").and_then(|t| t.get("created")));
            update_range(&mut start, &mut end, ts);
            if let Some(c) = o
                .get("path")
                .and_then(|p| p.get("cwd"))
                .and_then(|v| v.as_str())
            {
                if !c.is_empty() {
                    cwd = c.to_string();
                }
            }
            messages.push((ts, role == "user", txt));
        }
        if messages.is_empty() {
            continue;
        }
        // File names establish a deterministic fallback, not chronology.
        let n = messages.len();
        let mut ordered = messages.iter().all(|m| m.0.is_some());
        if ordered {
            messages.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            ordered = messages.windows(2).all(|pair| pair[0].0 != pair[1].0);
        }
        let mut prompts = Vec::new();
        let mut asst = Vec::new();
        let mut timeline = Vec::new();
        for (ts, user, txt) in messages {
            if user {
                if ordered {
                    timeline.push(Turn::prompt(prompts.len(), ts));
                }
                prompts.push(txt);
            } else {
                if ordered {
                    timeline.push(Turn::assistant(asst.len(), ts));
                }
                asst.push(txt);
            }
        }
        let title = titles.get(&sid).cloned().unwrap_or_default();
        if let Some(rec) = make_session(
            &sd, "opencode", sid, title, cwd, prompts, asst, start, end, n, 15,
        ) {
            out.push(rec.with_timeline(timeline));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 13. Generic JSON / JSONL Fallback (streaming line-by-line, zero Vec<Value> spike!)
// ---------------------------------------------------------------------------
fn generic_record(rec: &Value) -> Option<(bool, String, Option<f64>)> {
    let candidates = [Some(rec), rec.get("message"), rec.get("payload")];
    for holder in candidates.into_iter().flatten() {
        let Some(map) = holder.as_object() else {
            continue;
        };
        let mut is_user: Option<bool> = None;
        for k in ["role", "sender", "author", "from"] {
            if let Some(v) = map.get(k).and_then(|x| x.as_str()) {
                match v.to_ascii_lowercase().as_str() {
                    "user" | "human" | "me" | "client" => {
                        is_user = Some(true);
                        break;
                    }
                    "assistant" | "ai" | "model" | "gemini" | "bot" | "agent" | "completion" => {
                        is_user = Some(false);
                        break;
                    }
                    _ => {}
                }
            }
        }
        let Some(user_flag) = is_user else { continue };
        let mut text = String::new();
        for k in ["content", "text", "message", "body", "value"] {
            if map.contains_key(k) {
                let t = blocks_text(map.get(k));
                if !t.trim().is_empty() {
                    text = t;
                    break;
                }
            }
        }
        if text.trim().is_empty() {
            continue;
        }
        let mut ts = None;
        for k in ["timestamp", "created_at", "createdAt", "time", "date"] {
            ts = parse_ts(map.get(k)).or_else(|| parse_ts(rec.get(k)));
            if ts.is_some() {
                break;
            }
        }
        return Some((user_flag, text, ts));
    }
    None
}

fn parse_generic_from_value(path: &Path, obj: &Value) -> Option<RawSession> {
    let seq: &[Value] = match obj {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(map) => map
            .get("messages")
            .or_else(|| map.get("history"))
            .or_else(|| map.get("conversation"))
            .and_then(|v| v.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[]),
        _ => return None,
    };
    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut timeline = Vec::new();
    let mut start = None;
    let mut end = None;
    for rec in seq {
        let Some((is_user, text, ts)) = generic_record(rec) else {
            continue;
        };
        if is_boilerplate(&text) {
            continue;
        }
        update_range(&mut start, &mut end, ts);
        if is_user {
            timeline.push(Turn::prompt(prompts.len(), ts));
            prompts.push(text);
        } else {
            timeline.push(Turn::assistant(asst.len(), ts));
            asst.push(text);
        }
    }
    make_session(
        path,
        "generic",
        path_derived_id(path, "generic"),
        String::new(),
        String::new(),
        prompts,
        asst,
        start,
        end,
        timeline.len(),
        5,
    )
    .map(|s| s.with_timeline(timeline))
}

pub fn parse_generic(path: &Path) -> Result<Option<RawSession>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "md" || ext == "markdown" {
        return Ok(None);
    }
    if ext == "json" {
        let obj = read_json_checked(path)?;
        return Ok(parse_generic_from_value(path, &obj));
    }

    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut timeline = Vec::new();
    let mut start = None;
    let mut end = None;
    let mut bad_json_lines = 0usize;

    for_each_lossy_line(path, |line| {
        if line.trim().is_empty() {
            return;
        }
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            bad_json_lines += 1;
            return;
        };
        let Some((is_user, text, ts)) = generic_record(&rec) else {
            return;
        };
        if is_boilerplate(&text) {
            return;
        }
        update_range(&mut start, &mut end, ts);
        if is_user {
            timeline.push(Turn::prompt(prompts.len(), ts));
            prompts.push(text);
        } else {
            timeline.push(Turn::assistant(asst.len(), ts));
            asst.push(text);
        }
    })?;

    if prompts.is_empty() && asst.is_empty() && bad_json_lines > 0 {
        bail!(
            "incomplete or malformed JSONL in {} ({bad_json_lines} malformed line(s), 0 messages)",
            path.display()
        );
    }

    Ok(make_session(
        path,
        "generic",
        path_derived_id(path, "generic"),
        String::new(),
        String::new(),
        prompts,
        asst,
        start,
        end,
        timeline.len(),
        5,
    )
    .map(|s| s.with_timeline(timeline)))
}

// ---------------------------------------------------------------------------
// UTF-8 Safe Content Sniffer & Explicit-Hint Dispatcher
// ---------------------------------------------------------------------------
fn read_head_full(path: &Path, max_bytes: usize) -> Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        bail!("not a regular file");
    }
    let mut f = File::open(path)?;
    let mut buf = Vec::with_capacity(max_bytes.min(65536));
    let mut chunk = [0u8; 8192];
    while buf.len() < max_bytes {
        let want = (max_bytes - buf.len()).min(chunk.len());
        match f.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

pub fn sniff(path: &Path) -> &'static str {
    if path.is_dir() {
        return "opencode";
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");

    if compressed_rollout(path) {
        return "codex";
    }
    if path.ends_with(".segments/sessions.sqlite")
        || (ext == "zstd" && dsh::generation(path).is_some())
    {
        return "dsh";
    }
    if ext == "sqlite" || ext == "db" {
        return "codex_db";
    }
    if fname == "api_conversation_history.json" {
        return "cline";
    }
    if fname == "session.json" && path.to_string_lossy().contains(".continue") {
        return "continue";
    }

    let head = match read_head_full(path, 65536) {
        Ok(h) => h,
        Err(_) => return "generic",
    };

    if ext == "md" || ext == "markdown" {
        if fname.to_ascii_lowercase().contains("aider") || is_aider_header(&head) {
            return "aider";
        }
        return "generic";
    }
    if ext == "json" {
        if head.contains("\"responderUsername\"")
            || (head.contains("\"requests\"") && head.contains("\"response\""))
        {
            return "copilot";
        }
        if head.contains("\"mapping\"") && head.contains("\"create_time\"") {
            return "chatgpt";
        }
        if head.contains("\"chat_messages\"") {
            return "claude_web";
        }
        if head.contains("\"sessionId\"") && head.contains("\"history\"") {
            return "continue";
        }
        if head.contains("\"messages\"") || head.contains("\"history\"") {
            return "gemini";
        }
        return "generic";
    }

    if dsh::generation(path).is_some()
        && head
            .lines()
            .next()
            .and_then(|line| serde_json::from_str::<Value>(line).ok())
            .is_some_and(|header| header["type"] == "session" && header["version"].is_number())
    {
        return "dsh";
    }
    if head.contains("\"USER_INPUT\"") || head.contains("\"PLANNER_RESPONSE\"") {
        return "antigravity";
    }
    if head.contains("\"session_meta\"") || head.contains("\"response_item\"") {
        return "codex";
    }
    if head.contains("\"ai-title\"") || head.contains("\"session-meta\"") {
        return "workbuddy";
    }
    if CLAUDE_TYPE_RE.is_match(&head) && head.contains("\"sessionId\"") {
        return "claude";
    }
    if head.contains("\"type\":\"message\"") || head.contains("\"type\": \"message\"") {
        return "workbuddy";
    }
    "generic"
}

/// Checked session parser: enforces regular-file & size caps uniformly for ALL routes,
/// honors explicit `hint_agent` BEFORE sniffing, and propagates I/O/SQLite errors.
pub fn iter_sessions_with_outcome(path: &Path, hint_agent: Option<&str>) -> Result<ParseOutcome> {
    parse_checked(path, hint_agent, &mut false)
}

fn parse_checked(
    path: &Path,
    hint_agent: Option<&str>,
    subagent: &mut bool,
) -> Result<ParseOutcome> {
    if path.is_dir() {
        let sessions = parse_opencode_dir(path)?;
        return Ok(if sessions.is_empty() {
            ParseOutcome::Empty
        } else {
            ParseOutcome::Sessions(sessions)
        });
    }
    checked_file_size(path, size_cap_for(path, hint_agent.unwrap_or_default()))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mode = match hint_agent {
        Some("codex") if ext == "sqlite" || ext == "db" => "codex_db",
        Some(
            h @ ("antigravity" | "codex" | "dsh" | "claude" | "gemini" | "qwen" | "workbuddy"
            | "copilot" | "chatgpt" | "claude_web" | "aider" | "continue" | "cline"),
        ) => h,
        _ => sniff(path),
    };

    let wrap_many = |res: Result<Vec<RawSession>>| -> Result<ParseOutcome> {
        let v = res?;
        Ok(if v.is_empty() {
            ParseOutcome::Empty
        } else {
            ParseOutcome::Sessions(v)
        })
    };

    match mode {
        "dsh" => wrap_many(dsh::parse(path, &ext, subagent)),
        "chatgpt" | "claude_web" if export_archive(path, mode) => {
            wrap_many(export_zip::parse(path, mode))
        }
        "codex_db" if is_codex_history(path) => codex_db::parse(path),
        "codex_db" => Ok(ParseOutcome::Empty),
        "chatgpt" => wrap_many(parse_chatgpt_many(path)),
        "claude_web" => wrap_many(parse_claude_web_many(path)),
        "antigravity" => parse_antigravity_outcome(path),
        "codex" => parse_codex_outcome(path),
        "claude" => Ok(parse_claude_log(path, None, None, subagent)?.outcome),
        "gemini" => Ok(outcome_from_session(parse_gemini(path, "gemini")?)),
        "qwen" => Ok(outcome_from_session(parse_gemini(path, "qwen")?)),
        "workbuddy" => parse_workbuddy_outcome(path),
        "copilot" => Ok(outcome_from_session(parse_copilot(path)?)),
        "aider" => Ok(outcome_from_session(parse_aider_md(path)?)),
        "continue" => Ok(outcome_from_session(parse_continue(path)?)),
        "cline" => Ok(outcome_from_session(parse_cline(path)?)),
        _ => Ok(outcome_from_session(parse_generic(path)?)),
    }
}

pub fn iter_sessions_checked(path: &Path, hint_agent: Option<&str>) -> Result<Vec<RawSession>> {
    match iter_sessions_with_outcome(path, hint_agent)? {
        ParseOutcome::Sessions(v) | ParseOutcome::Mixed(v, _) => Ok(v),
        ParseOutcome::Excluded(_) | ParseOutcome::Empty => Ok(Vec::new()),
    }
}

pub fn iter_sessions(path: &Path, hint_agent: Option<&str>) -> Vec<RawSession> {
    iter_sessions_checked(path, hint_agent).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// All-Platform Auto-Discovery
// ---------------------------------------------------------------------------
pub fn default_roots() -> Vec<(&'static str, PathBuf)> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let mut roots: Vec<(&'static str, PathBuf)> = vec![
        (
            "antigravity",
            home.join(".gemini").join("antigravity").join("brain"),
        ),
        ("codex", home.join(".codex").join("sessions")),
        ("dsh", crate::config::dsh_home(&home).join("sessions")),
        ("claude", home.join(".claude").join("projects")),
        ("gemini", home.join(".gemini").join("tmp")),
        ("qwen", home.join(".qwen").join("tmp")),
        ("qwen", home.join(".iflow").join("tmp")),
        ("workbuddy", home.join(".workbuddy").join("projects")),
        ("workbuddy", home.join(".codebuddy").join("projects")),
        ("continue", home.join(".continue").join("sessions")),
        (
            "opencode",
            home.join(".local")
                .join("share")
                .join("opencode")
                .join("storage"),
        ),
    ];

    // Discover all `thread_history_*.sqlite` versions under ~/.codex instead of hardcoding `_1`
    let codex_dir = home.join(".codex");
    if let Ok(rd) = fs::read_dir(&codex_dir) {
        let mut dbs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("thread_history_") && n.ends_with(".sqlite"))
                    .unwrap_or(false)
            })
            .collect();
        dbs.sort();
        for db in dbs {
            roots.push(("codex", db));
        }
    }

    // Windows %LOCALAPPDATA%\opencode\storage (and macOS/Linux data_local_dir)
    if let Some(data_local) = dirs::data_local_dir() {
        let oc = data_local.join("opencode").join("storage");
        if !roots.iter().any(|(_, r)| r == &oc) {
            roots.push(("opencode", oc));
        }
    }

    let mut editor_bases: Vec<PathBuf> = Vec::new();
    if let Some(cfg_dir) = dirs::config_dir() {
        editor_bases.push(cfg_dir);
    }
    for cand in [
        home.join("Library").join("Application Support"),
        home.join(".config"),
        home.join("AppData").join("Roaming"),
        // Linux Flatpak & Snap VS Code config roots
        home.join(".var")
            .join("app")
            .join("com.visualstudio.code")
            .join("config"),
        home.join("snap")
            .join("code")
            .join("current")
            .join(".config"),
    ] {
        if !editor_bases.contains(&cand) {
            editor_bases.push(cand);
        }
    }

    let vscode_apps = [
        "Code",
        "Code - Insiders",
        "Cursor",
        "Windsurf",
        "VSCodium",
        "Trae",
        "Qoder",
        "Kiro",
        "Antigravity",
    ];
    for base in &editor_bases {
        for app in vscode_apps {
            let user_dir = base.join(app).join("User");
            roots.push((
                "cline",
                user_dir
                    .join("globalStorage")
                    .join("saoudrizwan.claude-dev")
                    .join("tasks"),
            ));
            roots.push((
                "cline",
                user_dir
                    .join("globalStorage")
                    .join("rooveterinaryinc.roo-cline")
                    .join("tasks"),
            ));
            roots.push(("copilot", user_dir.join("workspaceStorage")));
        }
    }

    roots
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SkippedSourceFile {
    pub agent: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub limit_bytes: u64,
    pub explicit_source: bool,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct DiscoveryReport {
    pub unsupported_logs: UnsupportedLogs,
    pub sources: Vec<DiscoveredSource>,
    pub skipped_files: Vec<SkippedSourceFile>,
    pub explicit_roots_all_skipped: Vec<PathBuf>,
}

pub(crate) fn export_archive(path: &Path, agent: &str) -> bool {
    matches!(agent, "chatgpt" | "claude_web")
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

fn size_cap_for(p: &Path, agent: &str) -> u64 {
    if (agent == "codex" && compressed_rollout(p)) || export_archive(p, agent) {
        return MAX_JSONL_BYTES;
    }
    match p.extension().and_then(|e| e.to_str()).unwrap_or("") {
        ext if ext.eq_ignore_ascii_case("jsonl") && agent != "dsh" => MAX_JSONL_BYTES,
        ext if ext.eq_ignore_ascii_case("jsonl") || ext.eq_ignore_ascii_case("zstd") => {
            MAX_DSH_BYTES
        }
        _ if sqlite_file(p) => MAX_SQLITE_BYTES,
        _ => MAX_JSON_BYTES,
    }
}

fn check_size_cap(
    p: &Path,
    agent: &str,
    explicit_source: bool,
    skipped: &mut Vec<SkippedSourceFile>,
) -> bool {
    check_size_metadata(p, regular_file_size(p), agent, explicit_source, skipped)
}

fn regular_file_size(path: &Path) -> Option<u64> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.is_file().then_some(meta.len())
}

fn within_all_limits(size: u64) -> bool {
    size <= MAX_JSON_BYTES
        .min(MAX_JSONL_BYTES)
        .min(MAX_DSH_BYTES)
        .min(MAX_SQLITE_BYTES)
}

fn check_size_metadata(
    p: &Path,
    size: Option<u64>,
    agent: &str,
    explicit_source: bool,
    skipped: &mut Vec<SkippedSourceFile>,
) -> bool {
    let Some(size) = size else {
        return false;
    };
    // Files below every cap need no extension or client-specific checks.
    if within_all_limits(size) {
        return true;
    }
    let limit = size_cap_for(p, agent);
    if size <= limit {
        return true;
    }
    if !skipped.iter().any(|s| s.path == p) {
        skipped.push(SkippedSourceFile {
            agent: agent.to_string(),
            path: p.to_path_buf(),
            size_bytes: size,
            limit_bytes: limit,
            explicit_source,
            reason: format!("exceeds size limit ({} bytes > {} bytes)", size, limit),
        });
    }
    false
}

fn walk_generic(
    root: &Path,
    agent: &str,
    explicit_source: bool,
    skipped: &mut Vec<SkippedSourceFile>,
    unsupported: &mut UnsupportedLogs,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root).max_depth(5).into_iter().flatten() {
        let p = entry.path();
        if !entry.file_type().is_file() {
            continue;
        }
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if JUNK_FILENAMES.contains(&fname)
            || (agent == "workbuddy" && fname.ends_with(".acp-session.json"))
            || unsupported.observe(agent, p)
        {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext != "jsonl" && ext != "json" && ext != "md" {
            continue;
        }
        if check_size_cap(p, agent, explicit_source, skipped) {
            out.push(entry.into_path());
        }
    }
    out.sort();
    out.dedup();
    out
}

fn files_under(
    root: &Path,
    agent: &str,
    explicit_source: bool,
    skipped: &mut Vec<SkippedSourceFile>,
    unsupported: &mut UnsupportedLogs,
    defer_sizes: bool,
) -> Vec<PathBuf> {
    let Ok(meta) = fs::metadata(root) else {
        return Vec::new();
    };
    if meta.is_file() {
        if fs::symlink_metadata(root).is_ok_and(|m| m.is_file()) && unsupported.observe(agent, root)
        {
            return Vec::new();
        }
        return if check_size_cap(root, agent, explicit_source, skipped) {
            vec![root.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    let mut siblings = false;
    let mut got = Vec::new();
    match agent {
        "dsh" => {
            got = dsh::files(root, unsupported);
            got.retain(|p| check_size_cap(p, agent, explicit_source, skipped));
        }
        "antigravity" => {
            if let Ok(rd) = fs::read_dir(root) {
                for entry in rd.flatten() {
                    let cand = entry
                        .path()
                        .join(".system_generated")
                        .join("logs")
                        .join("transcript.jsonl");
                    if entry.file_type().is_ok_and(|t| t.is_dir()) {
                        if let Some(logs) = cand.parent().and_then(|dir| fs::read_dir(dir).ok()) {
                            for file in logs
                                .flatten()
                                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                            {
                                unsupported.observe(agent, &file.path());
                            }
                        }
                    }
                    if check_size_cap(&cand, agent, explicit_source, skipped) {
                        got.push(cand);
                    }
                }
            }
        }
        "codex" | "claude" | "gemini" | "qwen" | "workbuddy" | "cline" | "copilot" | "continue" => {
            let depth = match agent {
                "codex" => 6,
                "workbuddy" | "cline" | "continue" => 3,
                _ => 4,
            };
            // Limit concurrent metadata reads and retain traversal order,
            // including oversized-file diagnostics.
            let mut candidates = Vec::new();
            let mut check = |paths: &mut Vec<PathBuf>| {
                if paths.len() < 128 {
                    got.extend(
                        paths
                            .drain(..)
                            .filter(|p| check_size_cap(p, agent, explicit_source, skipped)),
                    );
                    return;
                }
                let sizes: Vec<_> = paths
                    .par_iter()
                    .with_min_len(paths.len().div_ceil(8))
                    .map(|p| regular_file_size(p))
                    .collect();
                for (p, size) in paths.drain(..).zip(sizes) {
                    if check_size_metadata(&p, size, agent, explicit_source, skipped) {
                        got.push(p);
                    }
                }
            };
            siblings = true;
            let mut entries = WalkDir::new(root)
                .max_depth(depth)
                .into_iter()
                .flatten()
                .filter_map(|entry| {
                    let p = entry.path();
                    if !entry.file_type().is_file() {
                        return None;
                    }
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !name.ends_with(".jsonl")
                        && !name.ends_with(".json")
                        && unsupported.observe(agent, p)
                    {
                        return None;
                    }
                    siblings &= entry.depth() == 1;
                    let parent = || {
                        p.parent()
                            .and_then(Path::file_name)
                            .and_then(|n| n.to_str())
                    };
                    let ext = || p.extension().and_then(|x| x.to_str());
                    let matches = match agent {
                        "codex" => {
                            name.starts_with("rollout-")
                                && (name.ends_with(".jsonl") || compressed_rollout(p))
                        }
                        "claude" | "workbuddy" => ext() == Some("jsonl"),
                        "gemini" | "qwen" => ext() == Some("json") && parent() == Some("chats"),
                        "cline" => name == "api_conversation_history.json",
                        "copilot" => ext() == Some("json") && parent() == Some("chatSessions"),
                        "continue" => ext() == Some("json"),
                        _ => false,
                    };
                    matches.then(|| entry.into_path())
                });
            if defer_sizes && agent != "workbuddy" {
                got.extend(entries);
            } else {
                // Keep at most one additional batch while checking the current one.
                let mut next = Vec::new();
                let mut batch = 512;
                candidates.extend(entries.by_ref().take(batch));
                while candidates.len() == batch {
                    batch = (batch * 2).min(2048);
                    rayon::join(
                        || next.extend(entries.by_ref().take(batch)),
                        || check(&mut candidates),
                    );
                    std::mem::swap(&mut candidates, &mut next);
                }
                check(&mut candidates);
            }
        }
        "opencode" => {
            let msg = root.join("message");
            if msg.is_dir() && opencode_within_limits(root, explicit_source, skipped) {
                got.push(msg);
            }
        }
        _ => {}
    }

    if got.is_empty()
        && !matches!(
            agent,
            "antigravity" | "copilot" | "cline" | "opencode" | "dsh"
        )
    {
        return walk_generic(root, agent, explicit_source, skipped, unsupported);
    }
    // Native order is cheaper for siblings. The position of a directory
    // separator can change component order for nested paths, so verify it.
    got.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    if siblings {
        got.dedup_by(|a, b| a.as_os_str() == b.as_os_str());
    } else {
        if !got.is_sorted() {
            got.sort();
        }
        got.dedup();
    }
    got
}

impl crate::config::Config {
    fn discovery_defaults(&self) -> Vec<(&'static str, PathBuf)> {
        if self.sources_only {
            return Vec::new();
        }
        let mut roots = default_roots();
        if self.codex_archived_sessions {
            if let Some(home) = dirs::home_dir() {
                roots.push(("codex", home.join(".codex/archived_sessions")));
            }
        }
        roots
    }

    pub fn discover_sources(&self) -> DiscoveryReport {
        discover_roots(&self.sources, self.discovery_defaults(), false)
    }
    // Candidates for an unchanged archive only. Each path still requires
    // an independent size and signature check before it can be accepted.
    pub(crate) fn unchecked_candidates(&self) -> Vec<DiscoveredSource> {
        discover_roots(&self.sources, self.discovery_defaults(), true).sources
    }

    pub(crate) fn active_roots(&self) -> Vec<PathBuf> {
        self.discovery_defaults()
            .into_iter()
            .map(|(_, path)| path)
            .chain(self.sources.iter().map(|src| expand_tilde(&src.root)))
            .collect()
    }
}

pub fn discover_with_report(extra: &[SourceConfig], use_defaults: bool) -> DiscoveryReport {
    discover_roots(
        extra,
        if use_defaults {
            default_roots()
        } else {
            Vec::new()
        },
        false,
    )
}

fn discover_roots(
    extra: &[SourceConfig],
    defaults: Vec<(&str, PathBuf)>,
    defer_sizes: bool,
) -> DiscoveryReport {
    let mut sources = Vec::new();
    let mut skipped_files = Vec::new();
    let mut unsupported_logs = UnsupportedLogs::default();
    let mut explicit_roots_all_skipped = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let mut add = |agent: &str, root: PathBuf, explicit_source: bool| {
        let canon = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let mut key = format!("{}:{}", agent, canon.display());
        if cfg!(windows) {
            key = key.to_ascii_lowercase();
        }
        if !seen.insert(key) {
            return;
        }
        let skipped_before = skipped_files.len();
        let files = files_under(
            &root,
            agent,
            explicit_source,
            &mut skipped_files,
            &mut unsupported_logs,
            defer_sizes,
        );
        if !files.is_empty() {
            sources.push(DiscoveredSource {
                agent: agent.to_string(),
                root,
                files,
            });
        } else if explicit_source && skipped_files.len() > skipped_before {
            explicit_roots_all_skipped.push(root);
        }
    };

    for (agent, root) in defaults {
        add(agent, root, false);
    }
    for item in extra {
        let root = expand_tilde(&item.root);
        add(&item.agent, root, true);
    }
    // Prefer the active plain log, even when overlapping roots list the
    // compressed copy separately. Never shadow a file in a different directory.
    // Most archives contain only live logs. Avoid cloning and hashing all
    // their paths unless a compressed sibling actually needs resolution.
    if sources.iter().filter(|s| s.agent == "codex").any(|s| {
        s.files.iter().any(|p| {
            p.as_os_str().as_encoded_bytes().ends_with(b".jsonl.zst") && compressed_rollout(p)
        })
    }) {
        let plain: HashSet<_> = sources
            .iter()
            .filter(|s| s.agent == "codex")
            .flat_map(|s| &s.files)
            // A rejected live rollout must not silently fall back to stale history.
            .chain(
                skipped_files
                    .iter()
                    .filter(|s| s.agent == "codex")
                    .map(|s| &s.path),
            )
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .cloned()
            .collect();
        for src in sources.iter_mut().filter(|s| s.agent == "codex") {
            src.files
                .retain(|p| !compressed_rollout(p) || !plain.contains(&p.with_extension("")));
            if src.files.is_empty()
                && skipped_files.iter().any(|sk| {
                    sk.agent == "codex" && sk.explicit_source && sk.path.starts_with(&src.root)
                })
            {
                explicit_roots_all_skipped.push(src.root.clone());
            }
        }
    }
    sources.retain(|s| !s.files.is_empty());
    DiscoveryReport {
        unsupported_logs,
        sources,
        skipped_files,
        explicit_roots_all_skipped,
    }
}

pub fn discover(extra: &[SourceConfig], use_defaults: bool) -> Vec<DiscoveredSource> {
    discover_with_report(extra, use_defaults).sources
}

/// A file may also be listed under a nested source root. Keep each root
/// visible in the probe, but charge a path only to its first root per client.
/// Never modify the source inventories used to detect offline files.
pub fn probe_sources(mut sources: Vec<DiscoveredSource>) -> Vec<DiscoveredSource> {
    let mut seen = HashMap::<String, HashSet<PathBuf>>::new();
    for source in &mut sources {
        let files = seen.entry(source.agent.clone()).or_default();
        source.files.retain(|file| files.insert(file.clone()));
    }
    sources
}

#[cfg(test)]
mod source_access_tests {
    use super::*;

    #[test]
    fn external_sqlite_reads_committed_wal_without_trusting_schema_or_allowing_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.db");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE messages(content TEXT); INSERT INTO messages VALUES ('first');",
            )
            .unwrap();
        let reader = open_sqlite_readonly_busy(&path).unwrap();
        let pragma = |name| {
            reader
                .pragma_query_value(None, name, |r| r.get::<_, bool>(0))
                .unwrap()
        };
        assert!(!pragma("trusted_schema"));
        assert!(pragma("query_only"));
        assert!(reader.execute("DELETE FROM messages", []).is_err());
        writer
            .execute("INSERT INTO messages VALUES ('second')", [])
            .unwrap();
        let count: usize = reader
            .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn direct_document_readers_reject_an_extra_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conversation.json");
        let mut bytes = b"{}".to_vec();
        bytes.resize(MAX_JSON_BYTES as usize, b' ');
        fs::write(&path, &bytes).unwrap();
        assert!(read_json_checked(&path).is_ok());
        bytes.push(b' ');
        fs::write(&path, &bytes).unwrap();
        assert!(read_json_checked(&path).is_err());
        let md = dir.path().join(".aider.chat.history.md");
        fs::rename(path, &md).unwrap();
        assert!(parse_aider_md(&md).is_err());

        // Even with a stale in-limit size, do not read beyond the first
        // excess byte or accept an otherwise valid prefix.
        bytes.push(b' ');
        let mut input = bytes.as_slice();
        assert!(read_document_text(&mut input, MAX_JSON_BYTES).is_err());
        assert_eq!(input, b" ");
    }
}

#[cfg(test)]
mod bounded_lines_tests {
    use super::*;
    use std::io::{self, ErrorKind};

    // Keep the original two nested byte limits as an independent oracle.
    fn reference(
        input: impl Read,
        max_bytes: u64,
        max_line: usize,
        mut cb: impl FnMut(&[u8]),
    ) -> Result<()> {
        let mut reader = BufReader::new(input.take(max_bytes + 1));
        let mut buf = Vec::with_capacity(8192);
        let mut total = 0;
        loop {
            buf.clear();
            let n = reader
                .by_ref()
                .take(max_line as u64 + 1)
                .read_until(b'\n', &mut buf)?;
            if n == 0 {
                return Ok(());
            }
            total += n as u64;
            if total > max_bytes {
                bail!("source exceeds {max_bytes} bytes during read");
            }
            if n > max_line {
                bail!("line exceeds {max_line} bytes at byte {}", total - n as u64);
            }
            cb(&buf);
        }
    }

    #[derive(Clone)]
    struct ShortReads<'a> {
        data: &'a [u8],
        width: usize,
        calls: usize,
        fail_at_end: bool,
    }

    impl Read for ShortReads<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.calls += 1;
            if self.calls % 2 == 1 {
                return Err(ErrorKind::Interrupted.into());
            }
            if self.fail_at_end && self.data.is_empty() {
                return Err(io::Error::other("injected read failure"));
            }
            let n = self.width.min(buf.len());
            self.data.read(&mut buf[..n])
        }
    }

    fn compare(data: &[u8], width: usize, fail_at_end: bool, bytes: u64, line: usize) {
        let mut input = ShortReads {
            data,
            width,
            calls: 0,
            fail_at_end,
        };
        let mut old = input.clone();
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        let before = reference(&mut old, bytes, line, |s| expected.push(s.to_vec()));
        let after = read_bounded_lines(&mut input, bytes, line, |s| actual.push(s.to_vec()));
        assert_eq!(
            after.map_err(|e| e.to_string()),
            before.map_err(|e| e.to_string())
        );
        assert_eq!(actual, expected);
        assert_eq!((input.calls, input.data.len()), (old.calls, old.data.len()));
    }

    #[test]
    fn short_reads_preserve_bytes_and_limit_error_priority() {
        let data = b"\n\0\xff\r\nabc\rdef\nend";
        for width in [1, 2, 5, data.len()] {
            for bytes in 0..=data.len() + 1 {
                for line in 0..=data.len() + 1 {
                    compare(data, width, false, bytes as u64, line);
                }
            }
        }
    }

    #[test]
    fn read_failures_never_emit_a_partial_line() {
        let data = b"ok\n\nabc\r\ntail";
        for end in 0..=data.len() {
            for width in [1, 3, data.len()] {
                for (bytes, line) in [(99, 99), (8, 4), (7, 6), (8, 3)] {
                    compare(&data[..end], width, true, bytes, line);
                }
            }
        }
    }

    #[test]
    fn long_lines_cross_buffers_with_and_without_a_final_newline() {
        let mut data = b"ok\n".to_vec();
        data.resize(data.len() + 16384, b'x');
        for suffix in [b"".as_slice(), b"\n", b"tail\n"] {
            data.extend_from_slice(suffix);
            for line in [16383, 16384, 16385] {
                compare(&data, 8192, false, data.len() as u64, line);
            }
        }
    }
}
