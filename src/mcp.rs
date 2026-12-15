use crate::adapters;
use crate::builder::{self, BuildOptions, KbReadLock};
use crate::config::Config;
use crate::db::Database;
use crate::recall::{
    self, enforce_token_budget, format_search_report, gate_for_read, load_gate, read_topic_page,
    show_session_configured, GateCheck, SearchOptions,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::time::Instant;

const JSONRPC_PARSE_ERROR: i64 = -32700;
const JSONRPC_INVALID_REQUEST: i64 = -32600;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;
const JSONRPC_INTERNAL_ERROR: i64 = -32603;

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
const MAX_MCP_LINE_BYTES: usize = 1024 * 1024;
const MAX_MCP_BATCH_LEN: usize = 32;
const MAX_SEARCH_REPORT_TOKENS: usize = 4000;
const MAX_REFRESH_REPORT_TOKENS: usize = 2000;
const MAX_RELATED_REPORT_TOKENS: usize = 2500;
const MAX_STATUS_REPORT_TOKENS: usize = 2000;

#[derive(Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn internal_err(msg: impl Into<String>) -> RpcError {
    RpcError::new(JSONRPC_INTERNAL_ERROR, clip_echo(&msg.into(), 200))
}

fn clip_echo(s: &str, max_chars: usize) -> String {
    let mut it = s.chars();
    let head: String = it.by_ref().take(max_chars).collect();
    if it.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn shorten_home(p: &Path) -> String {
    if let Some(home) = dirs::home_dir() {
        if let Ok(rel) = p.strip_prefix(&home) {
            return format!("~/{}", rel.display());
        }
    }
    p.display().to_string()
}

fn write_json_line(out: &mut impl Write, resp: &Value) -> Result<bool> {
    let line = serde_json::to_string(resp)?;
    match writeln!(out, "{line}").and_then(|_| out.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Zero-dependency JSON-RPC 2.0 compliant stdio MCP server (`engram mcp`).
/// Enforces bounded line lengths, handles invalid UTF-8 with `-32700` instead of silent exit,
/// catches tool panics as `-32603`, and exits cleanly on `BrokenPipe`.
pub fn serve_stdio(cfg: &Config, kb_root: &Path) -> Result<()> {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut initialized = false;
    let mut buf: Vec<u8> = Vec::with_capacity(8192);

    loop {
        buf.clear();
        let mut oversized = false;
        // Read bounded up to MAX_MCP_LINE_BYTES + 1; if exceeded, drain until newline and return -32600!
        loop {
            let chunk = match reader.fill_buf() {
                Ok([]) => {
                    if buf.is_empty() {
                        return Ok(());
                    }
                    break;
                }
                Ok(c) => c,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    eprintln!("[mcp] stdin read error: {e}");
                    return Err(e.into());
                }
            };
            if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
                let take = nl + 1;
                if !oversized && buf.len() + take <= MAX_MCP_LINE_BYTES {
                    buf.extend_from_slice(&chunk[..take]);
                } else {
                    oversized = true;
                }
                reader.consume(take);
                break;
            } else {
                let len = chunk.len();
                if !oversized && buf.len() + len <= MAX_MCP_LINE_BYTES {
                    buf.extend_from_slice(chunk);
                } else {
                    oversized = true;
                }
                reader.consume(len);
            }
        }

        if oversized {
            let err_resp = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": JSONRPC_INVALID_REQUEST,
                    "message": format!("Invalid Request: message exceeds {MAX_MCP_LINE_BYTES} byte limit")
                }
            });
            if !write_json_line(&mut out, &err_resp)? {
                break;
            }
            continue;
        }

        let line = match std::str::from_utf8(&buf) {
            Ok(s) => s,
            Err(_) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": JSONRPC_PARSE_ERROR,
                        "message": "Parse error: invalid UTF-8 input"
                    }
                });
                if !write_json_line(&mut out, &err_resp)? {
                    break;
                }
                continue;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = process_json_line(cfg, kb_root, trimmed, &mut initialized) {
            if !write_json_line(&mut out, &resp)? {
                break;
            }
        }
    }
    Ok(())
}

/// Process one JSON-RPC 2.0 line (single request object OR permissive JSON-RPC 2.0 batch array).
/// Returns `None` if all messages were notifications.
pub fn process_json_line(
    cfg: &Config,
    kb_root: &Path,
    line: &str,
    initialized: &mut bool,
) -> Option<Value> {
    if line.len() > MAX_MCP_LINE_BYTES {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": {
                "code": JSONRPC_INVALID_REQUEST,
                "message": format!("Invalid Request: message exceeds {MAX_MCP_LINE_BYTES} byte limit")
            }
        }));
    }
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": JSONRPC_PARSE_ERROR,
                    "message": format!("Parse error: {}", clip_echo(&e.to_string(), 160))
                }
            }));
        }
    };

    match req {
        Value::Array(arr) => {
            if arr.is_empty() {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": JSONRPC_INVALID_REQUEST,
                        "message": "Invalid Request: empty JSON-RPC batch"
                    }
                }));
            }
            if arr.len() > MAX_MCP_BATCH_LEN {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": JSONRPC_INVALID_REQUEST,
                        "message": format!("Invalid Request: batch size exceeds max {MAX_MCP_BATCH_LEN}")
                    }
                }));
            }
            let mut out = Vec::new();
            let mut refresh_count = 0usize;
            for item in arr {
                if let Some(resp) =
                    process_single_value(cfg, kb_root, item, initialized, &mut refresh_count)
                {
                    out.push(resp);
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(Value::Array(out))
            }
        }
        single => {
            let mut refresh_count = 0usize;
            process_single_value(cfg, kb_root, single, initialized, &mut refresh_count)
        }
    }
}

fn process_single_value(
    cfg: &Config,
    kb_root: &Path,
    req: Value,
    initialized: &mut bool,
    refresh_count: &mut usize,
) -> Option<Value> {
    let Some(obj) = req.as_object() else {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": {
                "code": JSONRPC_INVALID_REQUEST,
                "message": "Invalid Request: JSON-RPC message must be an object"
            }
        }));
    };

    let id = obj.get("id").cloned();
    if let Some(ref id_val) = id {
        if !matches!(id_val, Value::String(_) | Value::Number(_) | Value::Null) {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": JSONRPC_INVALID_REQUEST,
                    "message": "Invalid Request: `id` must be string, number, or null"
                }
            }));
        }
    }

    let version_ok = obj
        .get("jsonrpc")
        .and_then(|v| v.as_str())
        .map(|s| s == "2.0")
        .unwrap_or(false);
    let method = obj.get("method").and_then(|v| v.as_str());

    if !version_ok || method.is_none() {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": id.unwrap_or(Value::Null),
            "error": {
                "code": JSONRPC_INVALID_REQUEST,
                "message": "Invalid Request: requires jsonrpc='2.0' and string method"
            }
        }));
    }
    let method = method.unwrap();
    let params = match obj.get("params") {
        None | Some(Value::Null) => json!({}),
        Some(v) if v.is_object() => v.clone(),
        Some(_) => {
            return if id.is_none() {
                None
            } else {
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "error": {
                        "code": JSONRPC_INVALID_PARAMS,
                        "message": "Invalid params: `params` must be an object"
                    }
                }))
            };
        }
    };

    let id = id?;

    if method == "initialize" {
        *initialized = true;
    } else if method != "ping" && !*initialized {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": JSONRPC_INVALID_REQUEST,
                "message": "Server not initialized: call `initialize` first"
            }
        }));
    }

    let rpc_res = catch_unwind(AssertUnwindSafe(|| {
        handle_rpc_inner(cfg, kb_root, method, &params, refresh_count)
    }));

    match rpc_res {
        Ok(Ok(result)) => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        })),
        Ok(Err(err)) => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": err.code,
                "message": clip_echo(&err.message, 200)
            }
        })),
        Err(_) => {
            eprintln!(
                "[mcp] panic caught while handling method `{}`",
                clip_echo(method, 64)
            );
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": JSONRPC_INTERNAL_ERROR,
                    "message": "Internal error: tool execution panicked"
                }
            }))
        }
    }
}

pub fn handle_rpc(cfg: &Config, kb_root: &Path, method: &str, params: &Value) -> Result<Value> {
    handle_rpc_checked(cfg, kb_root, method, params).map_err(|e| anyhow::anyhow!("{}", e.message))
}

pub fn handle_rpc_checked(
    cfg: &Config,
    kb_root: &Path,
    method: &str,
    params: &Value,
) -> std::result::Result<Value, RpcError> {
    let mut refresh_count = 0usize;
    handle_rpc_inner(cfg, kb_root, method, params, &mut refresh_count)
}

fn handle_rpc_inner(
    cfg: &Config,
    kb_root: &Path,
    method: &str,
    params: &Value,
    refresh_count: &mut usize,
) -> std::result::Result<Value, RpcError> {
    if !params.is_object() {
        return Err(RpcError::new(
            JSONRPC_INVALID_PARAMS,
            "params must be a JSON object",
        ));
    }
    match method {
        "initialize" => {
            let requested = match params.get("protocolVersion") {
                None => SUPPORTED_PROTOCOL_VERSIONS[0],
                Some(Value::String(s)) => s.as_str(),
                Some(_) => {
                    return Err(RpcError::new(
                        JSONRPC_INVALID_PARAMS,
                        "`protocolVersion` must be a string",
                    ));
                }
            };
            // Per MCP spec: echo client's version if supported, otherwise return server's latest supported version!
            let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                SUPPORTED_PROTOCOL_VERSIONS[0]
            };
            Ok(json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "engram",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let Some(obj) = params.as_object() else {
                return Err(RpcError::new(
                    JSONRPC_INVALID_PARAMS,
                    "tools/call params must be an object",
                ));
            };
            let Some(name) = obj.get("name").and_then(|v| v.as_str()) else {
                return Err(RpcError::new(
                    JSONRPC_INVALID_PARAMS,
                    "tools/call requires string `name`",
                ));
            };
            let args = match obj.get("arguments") {
                None => json!({}),
                Some(v) if v.is_object() => v.clone(),
                Some(_) => {
                    return Err(RpcError::new(
                        JSONRPC_INVALID_PARAMS,
                        "tools/call `arguments` must be an object",
                    ));
                }
            };
            dispatch_tool(cfg, kb_root, name, &args, refresh_count)
        }
        other => Err(RpcError::new(
            JSONRPC_METHOD_NOT_FOUND,
            format!("Method not found: {}", clip_echo(other, 120)),
        )),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "engram_status",
            "description": "Check Engram economic gate status (active/dormant), corpus statistics, and discovered AI client sources. Zero LLM cost.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "engram_refresh",
            "description": "Incrementally refresh the local SQLite FTS5 archive and multi-label wiki on CPU (0 tokens, skips unchanged files, serialized per KB).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "force": { "type": "boolean", "description": "Rebuild all files from scratch" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "engram_search",
            "description": "Search past conversations across 15+ AI clients using SQLite FTS5 BM25, code-aware tokenization, bilingual synonym expansion, and SQL-level filtering.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Required non-empty search keywords, technical identifier, or phrase" },
                    "since": { "type": "string", "description": "Optional time window e.g. '30d', '2w', '6m', '2026-01-01'" },
                    "agent": { "type": "string", "description": "Filter by client e.g. antigravity, claude, codex, dsh (DeepSeek Harness), copilot, cursor" },
                    "cwd": { "type": "string", "description": "Filter by workspace directory path segment" },
                    "tag": { "type": "string", "description": "Filter by exact topic or entity tag" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 20, "description": "Max hits to return (default 6, max 20)" },
                    "offset": { "type": "integer", "minimum": 0, "maximum": 500, "description": "Pagination offset (default 0)" },
                    "use_synonyms": { "type": "boolean", "description": "Enable bilingual tech synonym expansion (default true)" },
                    "force_gate": { "type": "boolean", "description": "Bypass dormant gate check ONLY when explicitly requested by the user (default false)" }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "engram_show",
            "description": "Inspect a specific historical session with an estimated token budget (up to 6000) and rule-based redaction.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Full session ID, canonical ID, or unique prefix" },
                    "mode": { "type": "string", "enum": ["summary", "conclusions", "full"], "description": "Output verbosity (default 'summary')" },
                    "query": { "type": "string", "description": "Optional keywords to highlight and locate matching turns first when mode='full'" },
                    "max_tokens": { "type": "integer", "minimum": 1, "maximum": 6000, "description": "Estimated token budget (default 1500, capped at 6000)" },
                    "force_gate": { "type": "boolean", "description": "Bypass dormant gate check ONLY when explicitly requested by the user" }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "engram_read_topic",
            "description": "Read a multi-label wiki topic page while honoring its measured read_hint (page/either/grep) and estimated token budget.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "topic": { "type": "string", "description": "Required non-empty topic name or slug" },
                    "filter_query": { "type": "string", "description": "Optional filter keywords for either/grep pages" },
                    "force_full": { "type": "boolean", "description": "Force full page read ONLY when explicitly requested by the user" },
                    "max_tokens": { "type": "integer", "minimum": 1, "maximum": 5000, "description": "Estimated token budget (default 3000, capped at 5000)" },
                    "force_gate": { "type": "boolean", "description": "Bypass dormant gate check ONLY when explicitly requested by the user" }
                },
                "required": ["topic"],
                "additionalProperties": false
            }
        },
        {
            "name": "engram_related",
            "description": "Traverse the local entity/topic co-occurrence graph to discover related technologies, topics, and shared sessions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "entity": { "type": "string", "description": "Required non-empty entity or topic name" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Max edges to return (default 10, max 50)" },
                    "force_gate": { "type": "boolean", "description": "Bypass dormant gate check ONLY when explicitly requested by the user" }
                },
                "required": ["entity"],
                "additionalProperties": false
            }
        }
    ])
}

fn validate_allowed_keys(args: &Value, allowed: &[&str]) -> std::result::Result<(), RpcError> {
    if let Some(map) = args.as_object() {
        for k in map.keys() {
            if !allowed.contains(&k.as_str()) {
                return Err(RpcError::new(
                    JSONRPC_INVALID_PARAMS,
                    format!("unknown parameter `{}`", clip_echo(k, 64)),
                ));
            }
        }
    }
    Ok(())
}

fn req_nonempty_str<'a>(args: &'a Value, key: &str) -> std::result::Result<&'a str, RpcError> {
    let Some(v) = args.get(key) else {
        return Err(RpcError::new(
            JSONRPC_INVALID_PARAMS,
            format!("missing required parameter `{key}`"),
        ));
    };
    let Some(s) = v.as_str() else {
        return Err(RpcError::new(
            JSONRPC_INVALID_PARAMS,
            format!("parameter `{key}` must be a string"),
        ));
    };
    if s.trim().is_empty() {
        return Err(RpcError::new(
            JSONRPC_INVALID_PARAMS,
            format!("parameter `{key}` must not be empty"),
        ));
    }
    Ok(s)
}

fn opt_str(args: &Value, key: &str) -> std::result::Result<Option<String>, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(RpcError::new(
            JSONRPC_INVALID_PARAMS,
            format!("parameter `{key}` must be a string"),
        )),
    }
}

fn opt_bool(args: &Value, key: &str, default: bool) -> std::result::Result<bool, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(RpcError::new(
            JSONRPC_INVALID_PARAMS,
            format!("parameter `{key}` must be a boolean"),
        )),
    }
}

fn opt_u64_positive(args: &Value, key: &str, default: u64) -> std::result::Result<u64, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => match v.as_u64() {
            Some(n) if n >= 1 => Ok(n),
            _ => Err(RpcError::new(
                JSONRPC_INVALID_PARAMS,
                format!("parameter `{key}` must be a positive integer (>= 1)"),
            )),
        },
    }
}

fn opt_u64_nonneg(args: &Value, key: &str, default: u64) -> std::result::Result<u64, RpcError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_u64().ok_or_else(|| {
            RpcError::new(
                JSONRPC_INVALID_PARAMS,
                format!("parameter `{key}` must be a non-negative integer"),
            )
        }),
    }
}

fn text_ok(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn text_err(msg: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": clip_echo(&msg, 400) }],
        "isError": true
    })
}

fn dispatch_tool(
    cfg: &Config,
    kb_root: &Path,
    name: &str,
    args: &Value,
    refresh_count: &mut usize,
) -> std::result::Result<Value, RpcError> {
    match name {
        "engram_status" => {
            validate_allowed_keys(args, &[])?;
            let _lock = KbReadLock::acquire(kb_root).map_err(|e| internal_err(e.to_string()))?;
            let gate = load_gate(kb_root);
            let discovery = adapters::discover_with_report(&cfg.sources, !cfg.sources_only);
            let src_summary: Vec<Value> = discovery
                .sources
                .iter()
                .map(|s| {
                    json!({
                        "agent": s.agent,
                        "files": s.files.len(),
                        "root": shorten_home(&s.root)
                    })
                })
                .collect();
            let mut build_incomplete = kb_root.join("_system").join("build.intent").exists();
            let stats = Database::open_readonly(kb_root).ok().map(|db| {
                if db.ensure_consistent_for_read(kb_root).is_err() {
                    build_incomplete = true;
                }
                let sessions = db.count_sessions().unwrap_or(0);
                let topics = db.load_topics(true).unwrap_or_default();
                let topic_pages = topics.iter().filter(|t| !t.is_archive).count();
                let archive_pages = topics.iter().filter(|t| t.is_archive).count();
                let graph_edges: usize = db
                    .conn
                    .query_row("SELECT COUNT(*) FROM entity_edges", [], |r| r.get(0))
                    .unwrap_or(0);
                json!({
                    "sessions": sessions,
                    "topic_pages": topic_pages,
                    "archive_pages": archive_pages,
                    "graph_edges": graph_edges
                })
            });
            let has_unindexed = builder::has_changes_in_sources(cfg, kb_root, &discovery.sources)
                .map_err(|e| internal_err(e.to_string()))?;
            let mut payload = json!({
                "kb_root": shorten_home(kb_root),
                "gate": gate,
                "has_unindexed_changes": has_unindexed,
                "stats": stats,
                "sources": src_summary
            });
            if !build_incomplete
                && has_unindexed
                && gate.as_ref().is_some_and(|g| g.status == "dormant")
            {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert(
                        "wake_hint".to_string(),
                        Value::String(
                            "Detected unindexed source changes while dormant; recall tools or engram_refresh will re-evaluate the gate automatically."
                                .to_string(),
                        ),
                    );
                }
            }
            if build_incomplete {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("build_incomplete".to_string(), Value::Bool(true));
                }
            }
            if !discovery.skipped_files.is_empty() {
                let skipped_summary: Vec<Value> = discovery
                    .skipped_files
                    .iter()
                    .map(|sk| {
                        json!({
                            "agent": sk.agent,
                            "path": shorten_home(&sk.path),
                            "size_bytes": sk.size_bytes,
                            "limit_bytes": sk.limit_bytes,
                            "reason": sk.reason
                        })
                    })
                    .collect();
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("skipped_files".to_string(), Value::Array(skipped_summary));
                }
            }
            let serialized = serde_json::to_string_pretty(&payload)
                .map_err(|e| internal_err(format!("serialization failed: {e}")))?;
            Ok(text_ok(enforce_token_budget(
                &serialized,
                MAX_STATUS_REPORT_TOKENS,
            )))
        }
        "engram_refresh" => {
            validate_allowed_keys(args, &["force"])?;
            if *refresh_count >= 1 {
                return Ok(text_err(
                    "refresh rate-limited: at most 1 refresh per JSON-RPC batch, including automatic refresh"
                        .to_string(),
                ));
            }
            *refresh_count += 1;
            let force = opt_bool(args, "force", false)?;
            match builder::run_build(
                cfg,
                kb_root,
                &BuildOptions {
                    force,
                    quiet: true,
                    allow_prune: false,
                },
            ) {
                Ok(mut summary) => {
                    if summary.warnings.len() > 10 {
                        let extra = summary.warnings.len() - 10;
                        summary.warnings.truncate(10);
                        summary
                            .warnings
                            .push(format!("... and {extra} more warnings"));
                    }
                    let serialized = serde_json::to_string_pretty(&summary)
                        .map_err(|e| internal_err(format!("serialization failed: {e}")))?;
                    Ok(text_ok(enforce_token_budget(
                        &serialized,
                        MAX_REFRESH_REPORT_TOKENS,
                    )))
                }
                Err(e) => Ok(text_err(format!("refresh failed: {e}"))),
            }
        }
        "engram_search" => {
            validate_allowed_keys(
                args,
                &[
                    "query",
                    "since",
                    "agent",
                    "cwd",
                    "tag",
                    "limit",
                    "offset",
                    "use_synonyms",
                    "force_gate",
                ],
            )?;
            let query = req_nonempty_str(args, "query")?.to_string();
            let since = opt_str(args, "since")?;
            if let Err(e) = recall::parse_since_strict(since.as_deref()) {
                return Err(RpcError::new(JSONRPC_INVALID_PARAMS, e.to_string()));
            }
            let agent = opt_str(args, "agent")?;
            let cwd = opt_str(args, "cwd")?;
            let tag = opt_str(args, "tag")?;
            let limit = opt_u64_positive(args, "limit", 6)?.clamp(1, 20) as usize;
            let offset = opt_u64_nonneg(args, "offset", 0)?;
            if offset > 500 {
                return Err(RpcError::new(
                    JSONRPC_INVALID_PARAMS,
                    "offset must be <= 500",
                ));
            }
            let offset = offset as usize;
            let use_synonyms = opt_bool(args, "use_synonyms", true)?;
            let force_gate = opt_bool(args, "force_gate", false)?;

            let _gate = match mcp_gate_guard(
                cfg,
                kb_root,
                force_gate,
                refresh_count,
                "语料未过回本门槛，跳过检索以省 token",
            ) {
                Ok(lock) => lock,
                Err(blocked) => return Ok(blocked),
            };
            let opts = SearchOptions {
                query,
                since,
                agent,
                cwd,
                tag,
                limit,
                offset,
                use_synonyms,
                force_gate,
            };
            let t0 = Instant::now();
            match recall::run_search(cfg, kb_root, &opts) {
                Ok((hits, primary, synonyms)) => {
                    let report =
                        format_search_report(&hits, &primary, &synonyms, t0.elapsed().as_millis());
                    Ok(text_ok(enforce_token_budget(
                        &report,
                        MAX_SEARCH_REPORT_TOKENS,
                    )))
                }
                Err(e) => Ok(text_err(format!("search failed: {e}"))),
            }
        }
        "engram_show" => {
            validate_allowed_keys(
                args,
                &["session_id", "mode", "query", "max_tokens", "force_gate"],
            )?;
            let sid = req_nonempty_str(args, "session_id")?;
            let mode = opt_str(args, "mode")?.unwrap_or_else(|| "summary".to_string());
            if !matches!(mode.as_str(), "summary" | "conclusions" | "full") {
                return Err(RpcError::new(
                    JSONRPC_INVALID_PARAMS,
                    "mode must be one of: summary, conclusions, full",
                ));
            }
            let query = opt_str(args, "query")?;
            let max_tokens = opt_u64_positive(args, "max_tokens", 1500)?.min(6000) as usize;
            let force_gate = opt_bool(args, "force_gate", false)?;
            let _gate =
                match mcp_gate_guard(cfg, kb_root, force_gate, refresh_count, "暂不展开会话")
                {
                    Ok(lock) => lock,
                    Err(blocked) => return Ok(blocked),
                };
            match show_session_configured(cfg, kb_root, sid, &mode, query.as_deref(), max_tokens) {
                Ok(Some(body)) => Ok(text_ok(body)),
                Ok(None) => Ok(text_err(format!(
                    "session not found: {}",
                    clip_echo(sid, 120)
                ))),
                Err(e) => Ok(text_err(format!("show failed: {e}"))),
            }
        }
        "engram_read_topic" => {
            validate_allowed_keys(
                args,
                &[
                    "topic",
                    "filter_query",
                    "force_full",
                    "max_tokens",
                    "force_gate",
                ],
            )?;
            let topic = req_nonempty_str(args, "topic")?;
            let filter_q = opt_str(args, "filter_query")?;
            let force_full = opt_bool(args, "force_full", false)?;
            let max_tokens = opt_u64_positive(args, "max_tokens", 3000)?.min(5000) as usize;
            let force_gate = opt_bool(args, "force_gate", false)?;
            let _gate =
                match mcp_gate_guard(cfg, kb_root, force_gate, refresh_count, "暂不读主题页")
                {
                    Ok(lock) => lock,
                    Err(blocked) => return Ok(blocked),
                };
            match read_topic_page(kb_root, topic, filter_q.as_deref(), force_full, max_tokens) {
                Ok(Some((_meta, content))) => Ok(text_ok(content)),
                Ok(None) => Ok(text_err(format!(
                    "topic not found: {}",
                    clip_echo(topic, 120)
                ))),
                Err(e) => Ok(text_err(format!("read_topic failed: {e}"))),
            }
        }
        "engram_related" => {
            validate_allowed_keys(args, &["entity", "limit", "force_gate"])?;
            let entity = req_nonempty_str(args, "entity")?;
            let limit = opt_u64_positive(args, "limit", 10)?.clamp(1, 50) as usize;
            let force_gate = opt_bool(args, "force_gate", false)?;
            let _gate =
                match mcp_gate_guard(cfg, kb_root, force_gate, refresh_count, "暂不查实体关联")
                {
                    Ok(lock) => lock,
                    Err(blocked) => return Ok(blocked),
                };
            let res = Database::open_readonly(kb_root).and_then(|db| {
                db.ensure_consistent_for_read(kb_root)?;
                db.related_entities(entity, limit)
            });
            match res {
                Ok(mut edges) => {
                    for e in &mut edges {
                        e.sessions.truncate(8);
                    }
                    let serialized = serde_json::to_string_pretty(&edges)
                        .map_err(|e| internal_err(format!("serialization failed: {e}")))?;
                    Ok(text_ok(enforce_token_budget(
                        &serialized,
                        MAX_RELATED_REPORT_TOKENS,
                    )))
                }
                Err(e) => Ok(text_err(format!("related lookup failed: {e}"))),
            }
        }
        other => Err(RpcError::new(
            JSONRPC_INVALID_PARAMS,
            format!("unknown tool: {}", clip_echo(other, 120)),
        )),
    }
}

fn mcp_gate_guard(
    cfg: &Config,
    kb_root: &Path,
    force_gate: bool,
    refresh_count: &mut usize,
    action: &str,
) -> Result<KbReadLock, Value> {
    let (check, lock) = gate_for_read(cfg, kb_root, force_gate, refresh_count)
        .map_err(|e| text_err(format!("gate check or refresh failed: {e}")))?;
    match check {
        GateCheck::Allowed => Ok(lock),
        GateCheck::Dormant(reason) => Err(text_ok(format!("[dormant] {action}：{reason}"))),
        GateCheck::Uninitialized(reason) => Err(text_err(format!("[uninitialized] {reason}"))),
        GateCheck::Corrupt(reason) => Err(text_err(format!("[corrupt_gate] {reason}"))),
    }
}
