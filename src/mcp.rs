use crate::builder::{self, BuildOptions, KbReadLock};
use crate::config::Config;
use crate::db::Database;
use crate::extract::est_tokens;
use crate::model::{BuildSummary, GraphEdge, Role};
use crate::recall::{
    self, enforce_token_budget, gate_for_read, load_gate, read_topic_page, show_session_configured,
    GateCheck, SearchOptions,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::borrow::Cow;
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
            recall::with_worktree_snapshot(|| {
                dispatch_tool(cfg, kb_root, name, &args, refresh_count)
            })
        }
        other => Err(RpcError::new(
            JSONRPC_METHOD_NOT_FOUND,
            format!("Method not found: {}", clip_echo(other, 120)),
        )),
    }
}

fn tool_definitions() -> &'static Value {
    use std::sync::LazyLock;

    // Local references share repeated property definitions in the bundled
    // template. MCP clients still receive complete, self-contained schemas.
    fn expand(value: &mut Value, defs: &Value) {
        match value {
            Value::Object(fields) => {
                if let Some(reference) = fields.get("$ref") {
                    assert_eq!(fields.len(), 1, "MCP schema references must stand alone");
                    let name = reference
                        .as_str()
                        .and_then(|s| s.strip_prefix("#/$defs/"))
                        .expect("expected a local MCP schema reference");
                    *value = defs
                        .get(name)
                        .expect("missing MCP schema definition")
                        .clone();
                } else {
                    for field in fields.values_mut() {
                        expand(field, defs);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    expand(item, defs);
                }
            }
            _ => {}
        }
    }

    static TOOLS: LazyLock<Value> = LazyLock::new(|| {
        let mut catalog: Value = serde_json::from_str(include_str!("mcp/tools.json"))
            .expect("invalid bundled MCP tool catalog");
        let defs = &mut catalog["$defs"];
        defs["role"]["enum"] = json!([Role::Prompt, Role::Assistant]);
        defs["kind"]["enum"] = json!(recall::DecisionKind::ALL);
        let mut tools = catalog["tools"].take();
        expand(&mut tools, &catalog["$defs"]);
        tools
    });
    &TOOLS
}

#[test]
fn tool_schemas_are_expanded_and_use_the_runtime_enums() {
    let tools = tool_definitions();
    let wire = tools.to_string();
    assert!(!wire.contains("\"$ref\"") && !wire.contains("\"$defs\""));
    let properties = |name: &str| {
        &tools
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()["inputSchema"]["properties"]
    };
    for name in ["engram_recall", "engram_search"] {
        assert_eq!(
            properties(name)["role"]["enum"],
            json!([Role::Prompt, Role::Assistant])
        );
    }
    let decisions = properties("engram_decisions");
    assert_eq!(decisions["kind"]["enum"], json!(recall::DecisionKind::ALL));
    assert_eq!(decisions["kinds"]["items"], decisions["kind"]);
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

fn search_role(args: &Value) -> std::result::Result<Option<Role>, RpcError> {
    if args.get("role").is_none() {
        return Ok(None);
    }
    <Role as clap::ValueEnum>::from_str(req_nonempty_str(args, "role")?, false)
        .map(Some)
        .map_err(|_| RpcError::new(JSONRPC_INVALID_PARAMS, "expected role prompt or assistant"))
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

fn flag(args: &Value, key: &str) -> std::result::Result<bool, RpcError> {
    match args.get(key) {
        None => Ok(false),
        Some(v) => v.as_bool().ok_or_else(|| {
            RpcError::new(JSONRPC_INVALID_PARAMS, format!("{key} must be a boolean"))
        }),
    }
}

fn parse_decision_view(args: &Value) -> std::result::Result<recall::DecisionView, RpcError> {
    use recall::DecisionView;
    let invalid = |message| RpcError::new(JSONRPC_INVALID_PARAMS, message);
    let parse = |value: &Value| {
        value
            .as_str()
            .and_then(|s| s.parse::<recall::DecisionKind>().ok())
            .ok_or_else(|| invalid("expected a valid timeline kind"))
    };
    let status = opt_bool(args, "status", false)?;
    if status && args.get("before").is_some() {
        return Err(invalid("before cannot be used with status=true"));
    }
    let overview = flag(args, "overview")?;
    let by_day = flag(args, "by_day")?;
    if by_day && !overview {
        return Err(invalid("by_day requires overview=true"));
    }
    if overview {
        if status
            || ["kind", "kinds", "cursor"]
                .into_iter()
                .any(|key| args.get(key).is_some())
        {
            return Err(invalid(
                "overview cannot be used with status=true, kind, kinds or cursor",
            ));
        }
        return Ok(if by_day {
            DecisionView::ByDay
        } else {
            DecisionView::Overview
        });
    }
    match (status, args.get("kind"), args.get("kinds")) {
        (true, None, None) => Ok(DecisionView::Status),
        (true, _, _) => Err(invalid("kind and kinds cannot be used with status=true")),
        (_, Some(_), Some(_)) => Err(invalid("kind and kinds are mutually exclusive")),
        (_, Some(value), None) => Ok(DecisionView::Timeline(Some(parse(value)?))),
        (_, None, Some(values)) => {
            let values = values
                .as_array()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| invalid("kinds must be a nonempty array of timeline kinds"))?;
            Ok(DecisionView::TimelineKinds(
                values.iter().map(parse).collect::<Result<_, _>>()?,
            ))
        }
        (_, None, None) => Ok(DecisionView::Timeline(None)),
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

// Budget the JSON document itself. Clipping its serialized text can leave
// half a quoted value or remove the closing braces.
fn refresh_report(mut summary: BuildSummary) -> Result<Value, RpcError> {
    let warnings = std::mem::take(&mut summary.warnings);
    let mut report = serde_json::to_value(&summary)
        .map_err(|e| internal_err(format!("serialization failed: {e}")))?;
    for kept in (0..=warnings.len().min(10)).rev() {
        report["warnings"] = json!(&warnings[..kept]);
        if kept < warnings.len() {
            report["warnings_omitted"] = json!(warnings.len() - kept);
        }
        let text = report.to_string();
        if est_tokens(&text) <= MAX_REFRESH_REPORT_TOKENS {
            return Ok(text_ok(text));
        }
    }
    // A zero-change build can reuse a gate with arbitrarily long text.
    // Keep the successful refresh and its counters visible even then.
    report["gate"] = json!({"status": summary.gate.status});
    report["gate_details_omitted"] = json!(true);
    Ok(text_ok(report.to_string()))
}

fn related_report(mut edges: Vec<GraphEdge>) -> Result<Value, RpcError> {
    let mut sessions_omitted = edges.iter().map(|edge| edge.sessions.len()).sum::<usize>();
    for edge in &mut edges {
        edge.sessions.truncate(8);
    }
    // Keep the ranked prefix and the original top-level array. Account for
    // omitted session references both within shown edges and in dropped ones.
    let mut text = String::from("[]");
    let mut shown = 0;
    for (i, edge) in edges.iter().enumerate() {
        let next = serde_json::to_string(&edges[..=i])
            .map_err(|e| internal_err(format!("serialization failed: {e}")))?;
        if est_tokens(&next) > MAX_RELATED_REPORT_TOKENS {
            break;
        }
        text = next;
        shown += 1;
        sessions_omitted -= edge.sessions.len();
    }
    let mut result = text_ok(text);
    if shown < edges.len() || sessions_omitted > 0 {
        result["_meta"] = json!({"engram":{
            "edges_omitted": edges.len() - shown,
            "sessions_omitted": sessions_omitted
        }});
    }
    Ok(result)
}

fn project_directory(cfg: &Config, cwd: &str) -> std::result::Result<(), RpcError> {
    let alias = cfg
        .workspace_aliases
        .keys()
        .any(|name| name.eq_ignore_ascii_case(cwd));
    if alias || crate::config::workspace_root(cwd).is_some() {
        Ok(())
    } else {
        Err(RpcError::new(
            JSONRPC_INVALID_PARAMS,
            "use an absolute project directory or a configured alias",
        ))
    }
}

fn measurement(args: &Value) -> std::result::Result<(bool, Option<&str>), RpcError> {
    let known = if args.get("if_known").is_some() {
        let token = req_nonempty_str(args, "if_known")?;
        crate::efficiency::validate_known(token)
            .map_err(|e| RpcError::new(JSONRPC_INVALID_PARAMS, e.to_string()))?;
        Some(token)
    } else {
        None
    };
    Ok((flag(args, "measure")? || known.is_some(), known))
}

fn measured_text(
    cfg: &Config,
    root: &Path,
    cwd: &str,
    mut text: String,
    sources: &[String],
    known: Option<&str>,
) -> Value {
    match crate::efficiency::measure(
        cfg,
        root,
        cwd,
        &mut text,
        sources.iter().map(String::as_str).collect(),
        known,
    ) {
        Ok(usage) => {
            let mut result = text_ok(text);
            result["_meta"] = json!({"engram":usage});
            result
        }
        Err(e) => text_err(format!("measurement failed: {e}")),
    }
}

// Only called after checking the tool name and its argument allowlist.
fn project_config<'a>(cfg: &'a Config, args: &Value) -> Result<Cow<'a, Config>, RpcError> {
    if !flag(args, "worktree_only")? {
        return Ok(Cow::Borrowed(cfg));
    }
    let cwd = req_nonempty_str(args, "cwd")?;
    if crate::config::workspace_root(cwd).is_none() {
        return Err(RpcError::new(
            JSONRPC_INVALID_PARAMS,
            "worktree_only requires an absolute cwd",
        ));
    }
    let mut scoped = Cow::Borrowed(cfg);
    scoped.to_mut().worktree_only = true;
    Ok(scoped)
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
            let discovery = cfg.discover_sources();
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
            let mut health = None;
            let mut health_error = None;
            let stats = Database::open_readonly(kb_root).ok().map(|db| {
                if db.ensure_consistent_for_read(kb_root).is_err() {
                    build_incomplete = true;
                } else {
                    match db.health(&discovery.skipped_files) {
                        Ok(report) => health = Some(report),
                        Err(err) => health_error = Some(err.to_string()),
                    }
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
                "server_version": env!("CARGO_PKG_VERSION"),
                "skill_bundle":crate::clients::bundle(),
                "kb_root": shorten_home(kb_root),
                "gate": gate,
                "has_unindexed_changes": has_unindexed,
                "health": health,
                "stats": stats,
                "unsupported_logs":discovery.unsupported_logs,
                "sources": src_summary
            });
            if let Some(err) = health_error {
                payload["health_error"] = json!(err);
            }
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
            // Keep the inner status document valid JSON even with many roots.
            for field in ["skipped_files", "sources", "health"] {
                if est_tokens(&payload.to_string()) <= MAX_STATUS_REPORT_TOKENS {
                    break;
                }
                if let Some(value) = payload.as_object_mut().and_then(|obj| obj.remove(field)) {
                    payload[format!("{field}_omitted")] = json!(value.as_array().map_or_else(
                        || value.as_object().map_or(0, |items| items.len()),
                        Vec::len
                    ));
                }
            }
            Ok(text_ok(payload.to_string()))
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
                Ok(summary) => refresh_report(summary),
                Err(e) => Ok(text_err(format!("refresh failed: {e}"))),
            }
        }
        "engram_recall" => {
            validate_allowed_keys(
                args,
                &[
                    "cwd",
                    "worktree_only",
                    "intent",
                    "query",
                    "rewrites",
                    "role",
                    "max_tokens",
                    "force_gate",
                    "measure",
                    "if_known",
                ],
            )?;
            let cfg = &project_config(cfg, args)?;
            let (measure, known) = measurement(args)?;
            let cwd = req_nonempty_str(args, "cwd")?;
            project_directory(cfg, cwd)?;
            let query = opt_str(args, "query")?.unwrap_or_default();
            let intent = if args.get("intent").is_some() {
                <recall::Intent as clap::ValueEnum>::from_str(
                    req_nonempty_str(args, "intent")?,
                    false,
                )
                .map_err(|e| RpcError::new(JSONRPC_INVALID_PARAMS, e))?
            } else {
                recall::Intent::Auto
            };
            let budget = if args.get("max_tokens").is_some() {
                Some(opt_u64_positive(args, "max_tokens", 1200)?.min(6000) as usize)
            } else {
                None
            };
            let force = opt_bool(args, "force_gate", false)?;
            let rewrites = match args.get("rewrites") {
                None => Vec::new(),
                Some(Value::Array(items)) if (1..=2).contains(&items.len()) => items
                    .iter()
                    .map(|v| {
                        v.as_str().map(str::to_owned).ok_or_else(|| {
                            RpcError::new(JSONRPC_INVALID_PARAMS, "rewrites must contain strings")
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Some(_) => {
                    return Err(RpcError::new(
                        JSONRPC_INVALID_PARAMS,
                        "rewrites must be an array of one or two queries",
                    ))
                }
            };
            let request = recall::Request::new_with_role(
                cfg,
                cwd,
                &query,
                intent,
                search_role(args)?,
                budget,
            )
            .and_then(|request| request.with_rewrites(rewrites))
            .map_err(|e| RpcError::new(JSONRPC_INVALID_PARAMS, e.to_string()))?;
            let _gate = match mcp_gate_guard(cfg, kb_root, force, refresh_count, "暂不查询项目")
            {
                Ok(lock) => lock,
                Err(blocked) => return Ok(blocked),
            };
            let resolved_cwd = request.cwd().to_owned();
            match request.run(cfg, kb_root) {
                Ok(answer) if measure => Ok(measured_text(
                    cfg,
                    kb_root,
                    &resolved_cwd,
                    answer.text,
                    &answer.sources,
                    known,
                )),
                Ok(answer) => Ok(text_ok(answer.text)),
                Err(e) => Ok(text_err(format!("recall failed: {e}"))),
            }
        }
        "engram_search" => {
            validate_allowed_keys(
                args,
                &[
                    "query",
                    "role",
                    "since",
                    "agent",
                    "cwd",
                    "worktree_only",
                    "tag",
                    "limit",
                    "offset",
                    "use_synonyms",
                    "force_gate",
                ],
            )?;
            let cfg = &project_config(cfg, args)?;
            let query = req_nonempty_str(args, "query")?.to_string();
            let role = search_role(args)?;
            let since = opt_str(args, "since")?;
            if let Err(e) = recall::parse_since_strict(since.as_deref()) {
                return Err(RpcError::new(JSONRPC_INVALID_PARAMS, e.to_string()));
            }
            let agent = opt_str(args, "agent")?;
            let cwd = opt_str(args, "cwd")?;
            let tag = opt_str(args, "tag")?;
            let limit = opt_u64_positive(args, "limit", 1)?.clamp(1, 20) as usize;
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

            let gate = match mcp_gate_guard(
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
                role,
                since,
                agent,
                cwd,
                tag,
                limit,
                offset,
                use_synonyms,
                force_gate,
            };
            if limit == 1 {
                return Ok(
                    match recall::search_preview(cfg, kb_root, &opts, MAX_SEARCH_REPORT_TOKENS) {
                        Ok(report) => text_ok(report),
                        Err(e) => text_err(format!("search failed: {e}")),
                    },
                );
            }
            let t0 = Instant::now();
            let (page, snapshot) = recall::search_page_with_snapshot(cfg, kb_root, &opts, &gate);
            match page {
                Ok(page) => {
                    let snapshot = match snapshot {
                        Ok(value) => value,
                        Err(e) => return Ok(text_err(format!("snapshot failed: {e}"))),
                    };
                    let report = snapshot.notice() + &page.report(t0.elapsed().as_millis());
                    Ok(text_ok(enforce_token_budget(
                        &report,
                        MAX_SEARCH_REPORT_TOKENS,
                    )))
                }
                Err(e) => Ok(text_err(format!("search failed: {e}"))),
            }
        }
        "engram_context" | "engram_decisions" | "engram_inbox" => {
            let decisions = name == "engram_decisions";
            let inbox = name == "engram_inbox";
            let shared: &[&str] = &[
                "cwd",
                "worktree_only",
                "since",
                "agent",
                "limit",
                "max_tokens",
                "force_gate",
            ];
            let specific: &[&str] = if decisions {
                &[
                    "query", "deep", "status", "overview", "by_day", "kind", "kinds", "cursor",
                    "before",
                ]
            } else if inbox {
                &[
                    "deep",
                    "state",
                    "view",
                    "cursor",
                    "catch_up",
                    "reason",
                    "summary",
                    "item",
                    "show_ids",
                    "compact",
                    "query",
                    "all_terms",
                    "any_term",
                ]
            } else {
                &["query", "brief", "measure", "if_known"]
            };
            validate_allowed_keys(args, &[shared, specific].concat())?;
            let cfg = &project_config(cfg, args)?;
            let (measure, known) = measurement(args)?;
            let brief = flag(args, "brief")?;
            let cwd = req_nonempty_str(args, "cwd")?.to_owned();
            project_directory(cfg, &cwd)?;
            let query = if inbox {
                String::new()
            } else if decisions {
                req_nonempty_str(args, "query")?.to_owned()
            } else {
                opt_str(args, "query")?.unwrap_or_default()
            };
            let since = opt_str(args, "since")?;
            let before = args
                .get("before")
                .map(|_| req_nonempty_str(args, "before"))
                .transpose()?;
            let range = recall::DecisionRange::parse(since.as_deref(), before)
                .map_err(|e| RpcError::new(JSONRPC_INVALID_PARAMS, e.to_string()))?;
            let agent = opt_str(args, "agent")?;
            let decision_view = parse_decision_view(args)?;
            let view = if args.get("view").is_some() {
                Some(
                    req_nonempty_str(args, "view")?
                        .parse::<recall::InboxView>()
                        .map_err(|_| RpcError::new(JSONRPC_INVALID_PARAMS, "invalid inbox view"))?,
                )
            } else {
                None
            };
            let all_terms = flag(args, "all_terms")?;
            let any_term = flag(args, "any_term")?;
            let inbox_query = if inbox && (all_terms || any_term || args.get("query").is_some()) {
                Some(
                    recall::InboxQuery::from_flags(
                        req_nonempty_str(args, "query")?,
                        all_terms,
                        any_term,
                    )
                    .map_err(|e| RpcError::new(JSONRPC_INVALID_PARAMS, e.to_string()))?,
                )
            } else {
                None
            };
            let catch_up = flag(args, "catch_up")?;
            let reason = if args.get("reason").is_some() {
                Some(
                    req_nonempty_str(args, "reason")?
                        .parse::<recall::ChangeReason>()
                        .map_err(|_| {
                            RpcError::new(JSONRPC_INVALID_PARAMS, "invalid change reason")
                        })?,
                )
            } else {
                None
            };
            let state =
                if args.get("state").is_some() {
                    let state = req_nonempty_str(args, "state")?;
                    Some(state.parse::<recall::DecisionStatus>().map_err(|_| {
                        RpcError::new(JSONRPC_INVALID_PARAMS, "invalid inbox state")
                    })?)
                } else {
                    None
                };
            let summary = flag(args, "summary")?;
            let compact = flag(args, "compact")?;
            let show_ids = flag(args, "show_ids")?;
            let item = if args.get("item").is_some() {
                Some(
                    req_nonempty_str(args, "item")?
                        .parse::<recall::InboxId>()
                        .map_err(|e| RpcError::new(JSONRPC_INVALID_PARAMS, e.to_string()))?,
                )
            } else {
                None
            };
            if compact && (summary || item.is_some()) {
                return Err(RpcError::new(
                    JSONRPC_INVALID_PARAMS,
                    "compact cannot be combined with summary or item",
                ));
            }
            if summary && (args.get("cursor").is_some() || item.is_some()) {
                return Err(RpcError::new(
                    JSONRPC_INVALID_PARAMS,
                    "summary cannot be combined with cursor or item",
                ));
            }
            let filter = recall::InboxFilter::new(view, state, reason, catch_up)
                .map_err(|e| RpcError::new(JSONRPC_INVALID_PARAMS, e.to_string()))?
                .with_summary(summary)
                .with_compact(compact)
                .with_query(inbox_query)
                .with_item(item, show_ids);
            let cursor = if args.get("cursor").is_some() {
                let token = req_nonempty_str(args, "cursor")?;
                Some(token.parse::<recall::DecisionCursor>().map_err(|_| {
                    RpcError::new(JSONRPC_INVALID_PARAMS, "invalid decision cursor")
                })?)
            } else {
                None
            };
            let deep = opt_bool(args, "deep", false)?;
            let ((default_limit, default_budget), max_limit, action) = if decisions {
                (recall::decision_defaults(deep), 12, "暂不追溯项目决策")
            } else if inbox {
                (recall::inbox_defaults(deep), 64, "暂不读取项目待办")
            } else {
                ((3, 1200), 8, "暂不读取项目上下文")
            };
            let limit = opt_u64_positive(args, "limit", default_limit as u64)?;
            if limit > max_limit {
                return Err(RpcError::new(
                    JSONRPC_INVALID_PARAMS,
                    format!("limit must be <= {max_limit}"),
                ));
            }
            let max_tokens =
                opt_u64_positive(args, "max_tokens", default_budget as u64)?.min(6000) as usize;
            let force_gate = opt_bool(args, "force_gate", false)?;
            let _gate = match mcp_gate_guard(cfg, kb_root, force_gate, refresh_count, action) {
                Ok(lock) => lock,
                Err(blocked) => return Ok(blocked),
            };
            let opts = SearchOptions {
                query,
                cwd: Some(cwd),
                since,
                agent,
                limit: limit as usize,
                force_gate,
                ..SearchOptions::default()
            };
            if measure {
                return match crate::efficiency::context_answer(
                    cfg, kb_root, &opts, max_tokens, brief,
                ) {
                    Ok(answer) => Ok(measured_text(
                        cfg,
                        kb_root,
                        opts.cwd.as_deref().unwrap(),
                        answer.text,
                        &answer.sources,
                        known,
                    )),
                    Err(e) => Ok(text_err(format!("context failed: {e}"))),
                };
            }
            if brief {
                return match recall::project_brief(cfg, kb_root, &opts, max_tokens) {
                    Ok(report) => Ok(text_ok(report.render(max_tokens))),
                    Err(e) => Ok(text_err(format!("brief failed: {e}"))),
                };
            }
            if !decisions && !inbox {
                return match recall::project_context(cfg, kb_root, &opts, max_tokens) {
                    Ok(report) => Ok(text_ok(report.render(max_tokens))),
                    Err(e) => Ok(text_err(format!("context failed: {e}"))),
                };
            }
            let (label, result) = if inbox {
                (
                    "inbox",
                    recall::filtered_inbox_page(
                        cfg,
                        kb_root,
                        &opts,
                        max_tokens,
                        filter,
                        cursor.as_ref(),
                    ),
                )
            } else {
                (
                    "decisions",
                    decision_view.page_in(cfg, kb_root, &opts, max_tokens, cursor.as_ref(), range),
                )
            };
            match result {
                Ok(report) => Ok(text_ok(report.render(max_tokens))),
                Err(e) => Ok(text_err(format!("{label} failed: {e}"))),
            }
        }
        "engram_show" => {
            validate_allowed_keys(
                args,
                &[
                    "session_id",
                    "mode",
                    "query",
                    "at",
                    "max_tokens",
                    "force_gate",
                ],
            )?;
            let sid = req_nonempty_str(args, "session_id")?;
            let has_at = args.get("at").is_some();
            let mode = opt_str(args, "mode")?;
            let mode = mode
                .as_deref()
                .unwrap_or(if has_at { "timeline" } else { "summary" });
            if !matches!(mode, "summary" | "conclusions" | "full" | "timeline") {
                return Err(RpcError::new(
                    JSONRPC_INVALID_PARAMS,
                    "mode must be one of summary, conclusions, full, timeline",
                ));
            }
            let query = opt_str(args, "query")?;
            let at =
                if has_at {
                    let location = req_nonempty_str(args, "at")?;
                    if query.is_some() || mode != "timeline" {
                        return Err(RpcError::new(
                            JSONRPC_INVALID_PARAMS,
                            "at requires timeline mode and cannot be combined with query",
                        ));
                    }
                    Some(location.parse::<recall::Reference>().map_err(|_| {
                        RpcError::new(JSONRPC_INVALID_PARAMS, "invalid at reference")
                    })?)
                } else {
                    None
                };
            let max_tokens = opt_u64_positive(args, "max_tokens", 1500)?.min(6000) as usize;
            let force_gate = opt_bool(args, "force_gate", false)?;
            let _gate =
                match mcp_gate_guard(cfg, kb_root, force_gate, refresh_count, "暂不展开会话")
                {
                    Ok(lock) => lock,
                    Err(blocked) => return Ok(blocked),
                };
            let body = match at {
                Some(at) => recall::show_at(kb_root, sid, &at, max_tokens),
                None => {
                    show_session_configured(cfg, kb_root, sid, mode, query.as_deref(), max_tokens)
                }
            };
            match body {
                Ok(Some(body)) => Ok(text_ok(body)),
                Ok(None) => Ok(text_err("session not found".to_string())),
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
                Ok(edges) => related_report(edges),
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
