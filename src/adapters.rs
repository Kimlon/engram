use crate::config::{expand_tilde, SourceConfig};
use crate::extract::{clean_text, is_boilerplate};
use crate::model::RawSession;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDateTime};
use regex::Regex;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;
use walkdir::WalkDir;

mod dsh;
pub(crate) use dsh::generation as dsh_generation;

const MAX_JSONL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_JSON_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SQLITE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_JSONL_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_MSG_CHARS: usize = 32_768;

/// Per-client parser rule version. Bump ONLY for clients whose parser behavior changes so upgrades
/// selectively re-parse affected files without invalidating unaffected client caches.
pub fn parser_version(agent: &str) -> u32 {
    match agent {
        "codex" | "antigravity" => 2,
        _ => 1,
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

/// Lossy, bounded-line reader for JSONL files: a single truncated/invalid UTF-8 byte never
/// aborts parsing the rest of the session, and pathological single-line files cannot OOM!
fn for_each_lossy_line(path: &Path, mut cb: impl FnMut(&str)) -> Result<()> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.len() > MAX_JSONL_LINE_BYTES {
            // Skip oversized single line instead of OOMing serde_json
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        cb(line.trim_end_matches(['\r', '\n']));
    }
    Ok(())
}

/// Stable path-derived ID for formats that lack native session UUIDs (e.g., aider / generic).
fn path_derived_id(path: &Path, fallback: &str) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut h = Sha256::new();
    h.update(canonical.to_string_lossy().as_bytes());
    let digest = format!("{:x}", h.finalize());
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    format!("{stem}-{}", &digest[..10])
}

/// Compute a high-precision dependency signature covering a source AND its write-side companion files
/// (SQLite `-wal`, Codex `sqlite/codex.db`, OpenCode `session/` dir).
/// Intentionally omits volatile `-shm` so read-only SQLite opens never self-invalidate cache!
pub fn dependency_signature(path: &Path, agent: &str) -> String {
    let canon_root = fs::canonicalize(path).unwrap_or_else(|_| crate::config::abs_path(path));
    let mut deps: Vec<PathBuf> = Vec::new();
    if canon_root.is_dir() {
        for e in WalkDir::new(&canon_root).max_depth(3).into_iter().flatten() {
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
        let ext = canon_root
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "sqlite" || ext == "db" {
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

    let mut h = Sha256::new();
    h.update(agent.as_bytes());
    for d in deps {
        let d_norm = fs::canonicalize(&d).unwrap_or(d);
        h.update(d_norm.to_string_lossy().as_bytes());
        match fs::metadata(&d_norm) {
            Ok(m) => {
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
            Err(_) => {
                h.update(b":missing;");
            }
        }
    }
    format!("{:x}", h.finalize())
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
    let prompts: Vec<String> = prompts
        .into_iter()
        .map(|s| truncate_chars(s.trim(), MAX_MSG_CHARS))
        .filter(|s| !s.is_empty())
        .collect();
    let asst: Vec<String> = asst
        .into_iter()
        .map(|s| truncate_chars(s.trim(), MAX_MSG_CHARS))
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
    })
}

fn update_range(start: &mut Option<f64>, end: &mut Option<f64>, ts: Option<f64>) {
    if let Some(t) = ts {
        *start = Some(start.map_or(t, |cur| cur.min(t)));
        *end = Some(end.map_or(t, |cur| cur.max(t)));
    }
}

fn read_json_checked(path: &Path) -> Result<Value> {
    let text =
        fs::read_to_string(path).with_context(|| format!("failed reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("invalid JSON in {}", path.display()))
}

#[derive(Debug)]
pub enum ParseOutcome {
    Sessions(Vec<RawSession>),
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
        ParseOutcome::Sessions(mut v) => Ok(v.pop()),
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
    let mut start = None;
    let mut end = None;
    let mut msgs = 0usize;
    let mut non_empty_lines = 0usize;
    let mut valid_json_lines = 0usize;
    let mut bad_json_lines = 0usize;

    for_each_lossy_line(path, |line| {
        if line.trim().is_empty() {
            return;
        }
        non_empty_lines += 1;
        if !line.contains("\"USER_INPUT\"") && !line.contains("\"PLANNER_RESPONSE\"") {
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
        update_range(&mut start, &mut end, parse_ts(rec.get("created_at")));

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
                    prompts.push(cleaned);
                    msgs += 1;
                }
            }
            "PLANNER_RESPONSE" => {
                asst.push(cleaned);
                msgs += 1;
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

    Ok(outcome_from_session(make_session(
        path,
        "antigravity",
        sid,
        String::new(),
        String::new(),
        prompts,
        asst,
        start,
        end,
        msgs,
        20,
    )))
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
pub fn parse_codex(path: &Path) -> Result<Option<RawSession>> {
    match parse_codex_outcome(path)? {
        ParseOutcome::Sessions(mut v) => Ok(v.pop()),
        ParseOutcome::Excluded(_) | ParseOutcome::Empty => Ok(None),
    }
}

fn parse_codex_outcome(path: &Path) -> Result<ParseOutcome> {
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let mut sid = UUID_RE
        .captures(fname)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| path_derived_id(path, "codex"));
    let mut cwd = String::new();
    let mut prompts: Vec<String> = Vec::new();
    let mut asst: Vec<String> = Vec::new();
    let mut start = None;
    let mut end = None;
    let mut msgs = 0usize;
    let mut seen_meta = false;
    let mut is_subagent = false;
    // Tracks whether the current turn already recorded a user prompt via `event_msg` before any assistant reply
    let mut last_event_prompt_pending: Option<String> = None;
    let mut non_empty_lines = 0usize;
    let mut valid_json_lines = 0usize;
    let mut bad_json_lines = 0usize;

    for_each_lossy_line(path, |line| {
        if is_subagent || line.trim().is_empty() {
            return;
        }
        non_empty_lines += 1;
        if !line.contains("\"response_item\"")
            && !line.contains("\"session_meta\"")
            && !line.contains("\"user_message\"")
        {
            return;
        }
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            bad_json_lines += 1;
            return;
        };
        valid_json_lines += 1;
        update_range(&mut start, &mut end, parse_ts(rec.get("timestamp")));
        let t = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let Some(p) = rec.get("payload").and_then(|v| v.as_object()) else {
            return;
        };
        match t {
            "session_meta" => {
                if !seen_meta {
                    seen_meta = true;
                    if let Some(id) = p
                        .get("session_id")
                        .or_else(|| p.get("id"))
                        .and_then(|v| v.as_str())
                    {
                        if !id.is_empty() {
                            sid = id.to_string();
                        }
                    }
                    if p.get("source")
                        .and_then(|v| v.as_object())
                        .map(|o| o.contains_key("subagent"))
                        .unwrap_or(false)
                    {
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
                if role != "user" && role != "assistant" {
                    return;
                }
                let raw_txt = blocks_text(p.get("content"));
                let cleaned = clean_text(&raw_txt);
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
                        prompts.push(trimmed.to_string());
                        msgs += 1;
                    }
                    last_event_prompt_pending = None;
                } else {
                    last_event_prompt_pending = None;
                    asst.push(trimmed.to_string());
                    msgs += 1;
                }
            }
            _ => {}
        }
    })?;

    if is_subagent {
        return Ok(ParseOutcome::Excluded(vec![format!("codex:{sid}")]));
    }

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

    Ok(outcome_from_session(make_session(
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
    )))
}

// ---------------------------------------------------------------------------
// 3. Codex Desktop Live SQLite
// ---------------------------------------------------------------------------
fn open_sqlite_readonly_busy(path: &Path) -> Result<Connection> {
    let con = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open SQLite DB {}", path.display()))?;
    con.execute_batch("PRAGMA busy_timeout = 2000; PRAGMA query_only = ON;")?;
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

fn codex_catalog(db_path: &Path) -> Result<HashMap<String, (String, String)>> {
    let mut map = HashMap::new();
    let Some(parent) = db_path.parent() else {
        return Ok(map);
    };
    let cand = parent.join("sqlite").join("codex.db");
    if !cand.exists() {
        return Ok(map);
    }
    let con = open_sqlite_readonly_busy(&cand)?;
    let Ok(mut stmt) =
        con.prepare("SELECT thread_id, display_title, cwd FROM local_thread_catalog")
    else {
        return Ok(map);
    };
    let rows = stmt.query_map([], |r| {
        let tid = value_ref_to_string(r.get_ref(0)?).unwrap_or_default();
        let title = value_ref_to_string(r.get_ref(1)?).unwrap_or_default();
        let cwd = value_ref_to_string(r.get_ref(2)?).unwrap_or_default();
        Ok((tid, title, cwd))
    })?;
    for (tid, title, cwd) in rows.flatten() {
        if !tid.is_empty() {
            map.insert(tid, (title, cwd));
        }
    }
    Ok(map)
}

pub fn parse_codex_db(path: &Path) -> Result<Vec<RawSession>> {
    let con = open_sqlite_readonly_busy(path)?;
    let catalog = codex_catalog(path).unwrap_or_default();
    let mut stmt = con
        .prepare(
            "SELECT thread_id, item_type, created_at_ms, item_json FROM thread_items \
             WHERE item_type IN ('userMessage', 'agentMessage') \
             ORDER BY thread_id, rollout_ordinal",
        )
        .with_context(|| format!("failed preparing thread_items query on {}", path.display()))?;

    #[derive(Default)]
    struct Acc {
        prompts: Vec<String>,
        asst: Vec<String>,
        start: Option<f64>,
        end: Option<f64>,
        msgs: usize,
    }

    let mut acc: HashMap<String, Acc> = HashMap::new();
    let rows = stmt.query_map([], |r| {
        let tid = value_ref_to_string(r.get_ref(0)?);
        let itype = value_ref_to_string(r.get_ref(1)?);
        let ts = value_ref_to_f64(r.get_ref(2)?);
        let blob = value_ref_to_string(r.get_ref(3)?);
        Ok((tid, itype, ts, blob))
    })?;

    for row in rows {
        let Ok((Some(tid), Some(itype), ts, Some(blob))) = row else {
            continue;
        };
        let Ok(item) = serde_json::from_str::<Value>(&blob) else {
            continue;
        };
        let txt = blocks_text(item.get("content"));
        if txt.trim().is_empty() || is_boilerplate(&txt) {
            continue;
        }
        let entry = acc.entry(tid).or_default();
        update_range(&mut entry.start, &mut entry.end, ts);
        entry.msgs += 1;
        if itype == "userMessage" {
            entry.prompts.push(txt);
        } else {
            entry.asst.push(txt);
        }
    }

    let mut out = Vec::new();
    for (tid, a) in acc {
        let (title, cwd) = catalog.get(&tid).cloned().unwrap_or_default();
        if let Some(mut rec) = make_session(
            path, "codex", tid, title, cwd, a.prompts, a.asst, a.start, a.end, a.msgs, 10,
        ) {
            rec.bytes = 0;
            out.push(rec);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 4. Claude Code JSONL
// ---------------------------------------------------------------------------
pub fn parse_claude(path: &Path) -> Result<Option<RawSession>> {
    match parse_claude_outcome(path)? {
        ParseOutcome::Sessions(mut v) => Ok(v.pop()),
        ParseOutcome::Excluded(_) | ParseOutcome::Empty => Ok(None),
    }
}

fn parse_claude_outcome(path: &Path) -> Result<ParseOutcome> {
    let mut sid = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path_derived_id(path, "claude"));
    let mut title = String::new();
    let mut cwd = String::new();
    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut start = None;
    let mut end = None;
    let mut msgs = 0usize;
    let mut bad_json_lines = 0usize;

    for_each_lossy_line(path, |line| {
        if line.trim().is_empty() {
            return;
        }
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            bad_json_lines += 1;
            return;
        };
        update_range(&mut start, &mut end, parse_ts(rec.get("timestamp")));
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
        msgs += 1;
        if role == "user" {
            prompts.push(txt);
        } else {
            asst.push(txt);
        }
    })?;

    if prompts.is_empty() && asst.is_empty() && bad_json_lines > 0 {
        bail!(
            "incomplete or malformed JSONL in {} ({bad_json_lines} malformed line(s), 0 messages)",
            path.display()
        );
    }

    Ok(outcome_from_session(make_session(
        path, "claude", sid, title, cwd, prompts, asst, start, end, msgs, 20,
    )))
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
    let mut start = base;
    let mut end = base;
    let mut n = 0usize;

    for m in msgs_arr {
        let Some(map) = m.as_object() else { continue };
        let role = map
            .get("type")
            .or_else(|| map.get("role"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        update_range(
            &mut start,
            &mut end,
            parse_ts(map.get("timestamp")).or(base),
        );
        let mut txt = blocks_text(map.get("content"));
        if txt.trim().is_empty() {
            txt = blocks_text(map.get("parts").or_else(|| map.get("text")));
        }
        if txt.trim().is_empty() || is_boilerplate(&txt) {
            continue;
        }
        match role.as_str() {
            "user" | "human" => {
                prompts.push(txt);
                n += 1;
            }
            "gemini" | "model" | "assistant" => {
                asst.push(txt);
                n += 1;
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
        n,
        15,
    ))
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
        ParseOutcome::Sessions(mut v) => Ok(v.pop()),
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
    let mut start = None;
    let mut end = None;
    let mut msgs = 0usize;
    let mut bad_json_lines = 0usize;

    for_each_lossy_line(path, |line| {
        if line.trim().is_empty() {
            return;
        }
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            bad_json_lines += 1;
            return;
        };
        update_range(
            &mut start,
            &mut end,
            parse_ts(rec.get("timestamp").or_else(|| rec.get("__timestamp"))),
        );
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
            msgs += 1;
            if role == "user" {
                prompts.push(txt);
            } else {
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
                msgs += 1;
                if role == "user" {
                    prompts.push(txt);
                } else {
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

    Ok(outcome_from_session(make_session(
        path,
        "workbuddy",
        sid,
        title,
        cwd,
        prompts,
        asst,
        start,
        end,
        msgs,
        15,
    )))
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
    let mut start = None;
    let mut end = None;
    let mut n = 0usize;

    for r in reqs {
        let Some(map) = r.as_object() else { continue };
        update_range(
            &mut start,
            &mut end,
            parse_ts(map.get("timestamp")).or_else(|| parse_ts(map.get("creationDate"))),
        );
        if let Some(text) = map
            .get("message")
            .and_then(|m| m.get("text"))
            .and_then(|v| v.as_str())
        {
            if !text.trim().is_empty() && !is_boilerplate(text) {
                prompts.push(text.to_string());
                n += 1;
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
                asst.push(buf.join("\n"));
                n += 1;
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
        n,
        15,
    ))
}

// ---------------------------------------------------------------------------
// 8. ChatGPT Export (follows `current_node` + skips thoughts/code/sonic_webpage noise)
// ---------------------------------------------------------------------------
fn parse_chatgpt_conv(conv: &Value, path: &Path) -> Option<RawSession> {
    let mapping = conv.get("mapping")?.as_object()?;

    let nodes: Vec<&Value> = if let Some(cur_id) = conv.get("current_node").and_then(|v| v.as_str())
    {
        if mapping.contains_key(cur_id) {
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
        }
    } else {
        sorted_mapping_nodes(mapping)
    };

    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut start = None;
    let mut end = None;
    let mut n = 0usize;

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
        update_range(&mut start, &mut end, parse_ts(m.get("create_time")));
        n += 1;
        if role == "user" {
            prompts.push(txt);
        } else {
            asst.push(txt);
        }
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
    let mut start = parse_ts(conv.get("created_at"));
    let mut end = parse_ts(conv.get("updated_at")).or(start);
    let mut n = 0usize;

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
        update_range(&mut start, &mut end, parse_ts(m.get("created_at")));
        match sender.as_str() {
            "human" | "user" => {
                prompts.push(txt);
                n += 1;
            }
            "assistant" => {
                asst.push(txt);
                n += 1;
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
        n,
        15,
    )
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
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if !is_aider_header(&text) {
        return Ok(None);
    }
    let parsed_start = AIDER_STARTED_RE
        .captures(&text)
        .and_then(|c| c.get(1))
        .and_then(|m| parse_ts(Some(&Value::String(m.as_str().to_string()))));

    let mut prompts = Vec::new();
    let mut asst = Vec::new();
    let mut n = 0usize;
    let mut cur: Option<String> = None;
    let mut buf: Vec<String> = Vec::new();
    let mut awaiting_prompt = false;
    let mut in_fence = false;

    let flush = |cur: &mut Option<String>,
                 buf: &mut Vec<String>,
                 prompts: &mut Vec<String>,
                 asst: &mut Vec<String>,
                 n: &mut usize| {
        if let Some(q) = cur.take() {
            let body = buf.join("\n").trim().to_string();
            buf.clear();
            if !q.trim().is_empty() && !q.trim_start().starts_with('/') {
                prompts.push(q.trim().to_string());
                *n += 1;
                if !body.is_empty() {
                    asst.push(body);
                    *n += 1;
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
                flush(&mut cur, &mut buf, &mut prompts, &mut asst, &mut n);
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
                    flush(&mut cur, &mut buf, &mut prompts, &mut asst, &mut n);
                    cur = Some(rest.to_string());
                    continue;
                }
            }
        }
        if cur.is_some() {
            buf.push(line.to_string());
        }
    }
    flush(&mut cur, &mut buf, &mut prompts, &mut asst, &mut n);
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
        n,
        15,
    ))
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
                let digest = format!("{:x}", h.finalize());
                got.id = format!("{parent_name}-{}", &digest[..6]);
            }
        }
    }
    Ok(Some(got))
}

// ---------------------------------------------------------------------------
// 12. OpenCode directory storage (handles both flat `<sid>/*.json` & nested `<sid>/message/*.json`)
// ---------------------------------------------------------------------------
pub fn parse_opencode_dir(root: &Path) -> Result<Vec<RawSession>> {
    let mut out = Vec::new();
    if !root.is_dir() {
        return Ok(out);
    }
    let mut titles: HashMap<String, String> = HashMap::new();
    if let Some(sess_root) = root.parent().map(|p| p.join("session")) {
        if sess_root.is_dir() {
            for entry in WalkDir::new(sess_root).max_depth(3).into_iter().flatten() {
                if entry.file_type().is_file()
                    && entry.path().extension().and_then(|e| e.to_str()) == Some("json")
                {
                    if let Ok(o) = read_json_checked(entry.path()) {
                        if let (Some(id), Some(title)) = (
                            o.get("id").and_then(|v| v.as_str()),
                            o.get("title").and_then(|v| v.as_str()),
                        ) {
                            titles.insert(id.to_string(), title.to_string());
                        }
                    }
                }
            }
        }
    }

    let rd = fs::read_dir(root).with_context(|| format!("read_dir {}", root.display()))?;
    let mut subdirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    subdirs.sort();

    for sd in subdirs {
        let sid = sd
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("opencode")
            .to_string();

        // Check nested `info/<sid>.json` for session title too
        let info_dir = sd.join("info");
        if !titles.contains_key(&sid) && info_dir.is_dir() {
            for e in WalkDir::new(&info_dir).max_depth(1).into_iter().flatten() {
                if e.file_type().is_file()
                    && e.path().extension().and_then(|x| x.to_str()) == Some("json")
                {
                    if let Ok(o) = read_json_checked(e.path()) {
                        if let Some(t) = o.get("title").and_then(|v| v.as_str()) {
                            if !t.trim().is_empty() {
                                titles.insert(sid.clone(), t.trim().to_string());
                                break;
                            }
                        }
                    }
                }
            }
        }

        // Scan `<sd>/message/*.json` if present, else `<sd>/*.json` (via max_depth 2 excluding `info/`)
        let msg_root = if sd.join("message").is_dir() {
            sd.join("message")
        } else {
            sd.clone()
        };
        let mut msg_files: Vec<PathBuf> = WalkDir::new(&msg_root)
            .max_depth(2)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| e.path().to_path_buf())
            .filter(|p| {
                p.extension().and_then(|e| e.to_str()) == Some("json")
                    && p.parent()
                        .and_then(|par| par.file_name())
                        .and_then(|n| n.to_str())
                        != Some("info")
            })
            .collect();
        msg_files.sort();

        let mut prompts = Vec::new();
        let mut asst = Vec::new();
        let mut start = None;
        let mut end = None;
        let mut cwd = String::new();
        let mut n = 0usize;

        for f in msg_files {
            let Ok(o) = read_json_checked(&f) else {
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
            update_range(
                &mut start,
                &mut end,
                parse_ts(o.get("time").and_then(|t| t.get("created"))),
            );
            if let Some(c) = o
                .get("path")
                .and_then(|p| p.get("cwd"))
                .and_then(|v| v.as_str())
            {
                if !c.is_empty() {
                    cwd = c.to_string();
                }
            }
            n += 1;
            if role == "user" {
                prompts.push(txt);
            } else {
                asst.push(txt);
            }
        }
        if n > 0 {
            let title = titles.get(&sid).cloned().unwrap_or_default();
            if let Some(mut rec) = make_session(
                &sd, "opencode", sid, title, cwd, prompts, asst, start, end, n, 15,
            ) {
                rec.path = sd.to_string_lossy().to_string();
                out.push(rec);
            }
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
    let mut start = None;
    let mut end = None;
    let mut n = 0usize;
    for rec in seq {
        let Some((is_user, text, ts)) = generic_record(rec) else {
            continue;
        };
        if is_boilerplate(&text) {
            continue;
        }
        update_range(&mut start, &mut end, ts);
        n += 1;
        if is_user {
            prompts.push(text);
        } else {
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
        n,
        5,
    )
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
    let mut start = None;
    let mut end = None;
    let mut n = 0usize;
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
        n += 1;
        if is_user {
            prompts.push(text);
        } else {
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
        n,
        5,
    ))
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
    if path.is_dir() {
        let sessions = parse_opencode_dir(path)?;
        return Ok(if sessions.is_empty() {
            ParseOutcome::Empty
        } else {
            ParseOutcome::Sessions(sessions)
        });
    }
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("failed stat on {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("refusing to parse non-regular file {}", path.display());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let max_bytes = size_cap_for(path);
    if meta.len() > max_bytes {
        bail!(
            "source file {} exceeds size cap ({} > {} bytes)",
            path.display(),
            meta.len(),
            max_bytes
        );
    }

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
        "dsh" => wrap_many(dsh::parse(path, &ext)),
        "codex_db" => {
            if path
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.contains("thread_history"))
                .unwrap_or(false)
            {
                wrap_many(parse_codex_db(path))
            } else {
                Ok(ParseOutcome::Empty)
            }
        }
        "chatgpt" => wrap_many(parse_chatgpt_many(path)),
        "claude_web" => wrap_many(parse_claude_web_many(path)),
        "antigravity" => parse_antigravity_outcome(path),
        "codex" => parse_codex_outcome(path),
        "claude" => parse_claude_outcome(path),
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
        ParseOutcome::Sessions(v) => Ok(v),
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
    pub sources: Vec<DiscoveredSource>,
    pub skipped_files: Vec<SkippedSourceFile>,
    pub explicit_roots_all_skipped: Vec<PathBuf>,
}

fn size_cap_for(p: &Path) -> u64 {
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "sqlite" | "db" => MAX_SQLITE_BYTES,
        "jsonl" | "zstd" => MAX_JSONL_BYTES,
        _ => MAX_JSON_BYTES,
    }
}

fn check_size_cap(
    p: &Path,
    agent: &str,
    explicit_source: bool,
    skipped: &mut Vec<SkippedSourceFile>,
) -> bool {
    let Ok(meta) = fs::symlink_metadata(p) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let limit = size_cap_for(p);
    if meta.len() <= limit {
        return true;
    }
    if !skipped.iter().any(|s| s.path == p) {
        skipped.push(SkippedSourceFile {
            agent: agent.to_string(),
            path: p.to_path_buf(),
            size_bytes: meta.len(),
            limit_bytes: limit,
            explicit_source,
            reason: format!(
                "exceeds size limit ({} bytes > {} bytes)",
                meta.len(),
                limit
            ),
        });
    }
    false
}

fn walk_generic(
    root: &Path,
    agent: &str,
    explicit_source: bool,
    skipped: &mut Vec<SkippedSourceFile>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root).max_depth(5).into_iter().flatten() {
        let p = entry.path();
        if !entry.file_type().is_file() {
            continue;
        }
        let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if JUNK_FILENAMES.contains(&fname) {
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
            out.push(p.to_path_buf());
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
) -> Vec<PathBuf> {
    if !root.exists() {
        return Vec::new();
    }
    if root.is_file() {
        return if check_size_cap(root, agent, explicit_source, skipped) {
            vec![root.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    let mut got = Vec::new();
    match agent {
        "dsh" => {
            got = dsh::files(root);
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
                    if check_size_cap(&cand, agent, explicit_source, skipped) {
                        got.push(cand);
                    }
                }
            }
        }
        "codex" => {
            for e in WalkDir::new(root).max_depth(6).into_iter().flatten() {
                let p = e.path();
                if e.file_type().is_file() {
                    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    if name.starts_with("rollout-")
                        && name.ends_with(".jsonl")
                        && check_size_cap(p, agent, explicit_source, skipped)
                    {
                        got.push(p.to_path_buf());
                    }
                }
            }
        }
        "claude" => {
            for e in WalkDir::new(root).max_depth(4).into_iter().flatten() {
                let p = e.path();
                if e.file_type().is_file()
                    && p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && check_size_cap(p, agent, explicit_source, skipped)
                {
                    got.push(p.to_path_buf());
                }
            }
        }
        "gemini" | "qwen" => {
            for e in WalkDir::new(root).max_depth(4).into_iter().flatten() {
                let p = e.path();
                if e.file_type().is_file()
                    && p.extension().and_then(|x| x.to_str()) == Some("json")
                    && p.parent()
                        .and_then(|x| x.file_name())
                        .and_then(|s| s.to_str())
                        == Some("chats")
                    && check_size_cap(p, agent, explicit_source, skipped)
                {
                    got.push(p.to_path_buf());
                }
            }
        }
        "workbuddy" => {
            for e in WalkDir::new(root).max_depth(3).into_iter().flatten() {
                let p = e.path();
                if e.file_type().is_file()
                    && p.extension().and_then(|x| x.to_str()) == Some("jsonl")
                    && check_size_cap(p, agent, explicit_source, skipped)
                {
                    got.push(p.to_path_buf());
                }
            }
        }
        "cline" => {
            for e in WalkDir::new(root).max_depth(3).into_iter().flatten() {
                let p = e.path();
                if e.file_type().is_file()
                    && p.file_name().and_then(|s| s.to_str())
                        == Some("api_conversation_history.json")
                    && check_size_cap(p, agent, explicit_source, skipped)
                {
                    got.push(p.to_path_buf());
                }
            }
        }
        "copilot" => {
            for e in WalkDir::new(root).max_depth(4).into_iter().flatten() {
                let p = e.path();
                if e.file_type().is_file()
                    && p.extension().and_then(|x| x.to_str()) == Some("json")
                    && p.parent()
                        .and_then(|x| x.file_name())
                        .and_then(|s| s.to_str())
                        == Some("chatSessions")
                    && check_size_cap(p, agent, explicit_source, skipped)
                {
                    got.push(p.to_path_buf());
                }
            }
        }
        "continue" => {
            for e in WalkDir::new(root).max_depth(3).into_iter().flatten() {
                let p = e.path();
                if e.file_type().is_file()
                    && p.extension().and_then(|x| x.to_str()) == Some("json")
                    && check_size_cap(p, agent, explicit_source, skipped)
                {
                    got.push(p.to_path_buf());
                }
            }
        }
        "opencode" => {
            let msg = root.join("message");
            if msg.is_dir() {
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
        got = walk_generic(root, agent, explicit_source, skipped);
    }
    got.sort();
    got.dedup();
    got
}

pub fn discover_with_report(extra: &[SourceConfig], use_defaults: bool) -> DiscoveryReport {
    let mut sources = Vec::new();
    let mut skipped_files = Vec::new();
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
        let files = files_under(&root, agent, explicit_source, &mut skipped_files);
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

    if use_defaults {
        for (agent, root) in default_roots() {
            add(agent, root, false);
        }
    }
    for item in extra {
        let root = expand_tilde(&item.root);
        add(&item.agent, root, true);
    }
    DiscoveryReport {
        sources,
        skipped_files,
        explicit_roots_all_skipped,
    }
}

pub fn discover(extra: &[SourceConfig], use_defaults: bool) -> Vec<DiscoveredSource> {
    discover_with_report(extra, use_defaults).sources
}
