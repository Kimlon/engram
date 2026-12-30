use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::db::Database;
use engram::extract::est_tokens;
use engram::mcp::{handle_rpc_checked, RpcError};
use engram::model::GraphEdge;
use engram::recall::load_gate;
use serde_json::{json, Value};
use std::fs;
use tempfile::TempDir;

#[test]
fn compact_catalog_preserves_search_defaults_and_opt_in_guidance() {
    let kb = TempDir::new().unwrap();
    let cfg = Config {
        sources_only: true,
        ..Config::default()
    };
    let listed = handle_rpc_checked(&cfg, kb.path(), "tools/list", &json!({})).unwrap();
    let tools = listed["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 10);
    // The compact JSON was 12,932 bytes in v2.0.0. Check growth without a tokenizer dependency.
    let bytes = serde_json::to_vec(tools).unwrap().len();
    assert!(bytes <= 9_000, "tools/list grew to {bytes} bytes");

    let properties = |name: &str| {
        &tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"]["properties"]
    };
    let search = properties("engram_search");
    assert_eq!(search["limit"]["default"], 1);
    assert_eq!(search["limit"]["minimum"], 1);
    assert_eq!(search["limit"]["maximum"], 20);
    assert_eq!(search["offset"]["default"], 0);
    assert_eq!(search["use_synonyms"]["default"], true);
    let recall = properties("engram_recall");
    assert!(recall["intent"]["enum"]
        .as_array()
        .unwrap()
        .contains(&json!("reflect")));
    let rewrites = &recall["rewrites"];
    assert_eq!(rewrites["type"], "array");
    assert_eq!(rewrites["minItems"], 1);
    assert_eq!(rewrites["maxItems"], 2);
    assert_eq!(rewrites["items"]["type"], "string");
    assert_eq!(rewrites["items"]["maxLength"], 512);

    let opt_in = |flag: &Value| {
        flag["description"]
            .as_str()
            .unwrap()
            .contains("explicit user request")
    };
    for name in [
        "engram_recall",
        "engram_search",
        "engram_context",
        "engram_decisions",
        "engram_inbox",
        "engram_show",
        "engram_read_topic",
        "engram_related",
    ] {
        let gate = &properties(name)["force_gate"];
        assert_eq!(gate["default"], false, "{name}");
        assert!(opt_in(gate), "{name}");
        assert!(gate["description"].as_str().unwrap().contains("refresh"));
    }
    assert!(opt_in(&properties("engram_read_topic")["force_full"]));
    let any = &properties("engram_inbox")["any_term"];
    assert_eq!(any["default"], false);
    assert!(opt_in(any));
    assert!(any["description"]
        .as_str()
        .unwrap()
        .contains("never as fallback"));
}

fn add_session(dir: &TempDir, i: usize) {
    let id = format!("s{i}");
    let meta = json!({"type":"session_meta","payload":{"id":id,"cwd":"/work/reader"}});
    let user =
        json!({"type":"event_msg","payload":{"type":"user_message","message":"Review cedar"}});
    fs::write(
        dir.path().join(format!("logs/rollout-{id}.jsonl")),
        format!("{meta}\n{user}\n"),
    )
    .unwrap();
}

fn dormant() -> (TempDir, Config) {
    let dir = TempDir::new().unwrap();
    let logs = dir.path().join("logs");
    fs::create_dir(&logs).unwrap();
    add_session(&dir, 0);
    let cfg: Config = serde_json::from_value(json!({
        "sources_only":true, "sources":[{"agent":"codex","root":logs}],
        "kb_root":dir.path().join("kb"), "workspace_aliases":{"book":["/work/reader"]}
    }))
    .unwrap();
    let build = run_build(&cfg, cfg.kb_root.as_ref(), &BuildOptions::default()).unwrap();
    assert_eq!(build.gate.status, "dormant");
    assert_eq!(build.gate.sessions, 1);
    (dir, cfg)
}

fn call(cfg: &Config, name: &str, arguments: Value) -> Result<Value, RpcError> {
    handle_rpc_checked(
        cfg,
        cfg.kb_root.as_ref(),
        "tools/call",
        &json!({ "name": name, "arguments": arguments }),
    )
}

#[test]
fn project_tools_reject_relative_and_unbound_names_before_refresh() {
    let (dir, cfg) = dormant();
    add_session(&dir, 1);
    for name in [
        "engram_context",
        "engram_decisions",
        "engram_inbox",
        "engram_recall",
    ] {
        for cwd in [".", "./reader", "reader", "/../reader"] {
            let args = json!({"cwd":cwd,"query":"cedar"});
            assert_eq!(
                call(&cfg, name, args).unwrap_err().code,
                -32602,
                "{name}: {cwd}"
            );
        }
        for invalid in [json!("true"), json!(1)] {
            let args = json!({"cwd":"book","query":"cedar","force_gate":invalid});
            assert_eq!(call(&cfg, name, args).unwrap_err().code, -32602, "{name}");
        }
    }
    assert_eq!(load_gate(cfg.kb_root.as_ref()).unwrap().sessions, 1);
    let result = call(
        &cfg,
        "engram_search",
        json!({"cwd":"reader","query":"cedar","force_gate":true}),
    )
    .unwrap();
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("codex:s0"));
}

#[test]
fn dormant_tools_advertise_refresh_and_never_bypass_the_gate_with_null() {
    let (dir, cfg) = dormant();
    let listed = handle_rpc_checked(&cfg, cfg.kb_root.as_ref(), "tools/list", &json!({})).unwrap();
    for (i, name) in [
        "engram_recall",
        "engram_decisions",
        "engram_inbox",
        "engram_context",
    ]
    .iter()
    .enumerate()
    {
        add_session(&dir, i + 1);
        let args = json!({"cwd":"BOOK","query":"cedar","force_gate":null});
        let result = call(&cfg, name, args).unwrap();
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("[dormant]"));
        assert_eq!(
            load_gate(cfg.kb_root.as_ref()).unwrap().sessions,
            i + 2,
            "{name}"
        );
    }
    for tool in listed["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let read_only = &tool["annotations"]["readOnlyHint"];
        if matches!(name, "engram_recall" | "engram_decisions" | "engram_inbox") {
            assert_eq!(read_only, false, "{name}");
        } else {
            assert_ne!(read_only, true, "{name}");
        }
    }
}

#[test]
fn related_keeps_ordered_whole_edges_with_counts_outside_the_array() {
    let (_dir, cfg) = dormant();
    let edges: Vec<_> = (0..50)
        .map(|i| GraphEdge {
            source: "cedar".into(),
            target: format!("实体{i:02}"),
            weight: 50 - i,
            sessions: (0..9)
                .map(|j| format!("codex:{i}-{j}-{}", "读\"".repeat(16)))
                .collect(),
        })
        .collect();
    Database::open(cfg.kb_root.as_ref())
        .unwrap()
        .replace_graph_and_topics(&edges, &[])
        .unwrap();
    let result = call(
        &cfg,
        "engram_related",
        json!({"entity":"cedar","limit":50,"force_gate":true}),
    )
    .unwrap();
    assert_eq!(result["isError"], false);
    let text = result["content"][0]["text"].as_str().unwrap();
    let rows: Vec<GraphEdge> = serde_json::from_str(text).unwrap();
    assert!(est_tokens(text) <= 2500);
    assert!(!rows.is_empty() && rows.len() < edges.len());
    for (actual, expected) in rows.iter().zip(&edges) {
        assert_eq!(actual.target, expected.target);
        assert_eq!(actual.sessions, expected.sessions[..8]);
    }
    let info = &result["_meta"]["engram"];
    assert_eq!(info["edges_omitted"], edges.len() - rows.len());
    assert_eq!(info["sessions_omitted"], edges.len() * 9 - rows.len() * 8);
    let one = call(
        &cfg,
        "engram_related",
        json!({"entity":"cedar","limit":1,"force_gate":true}),
    )
    .unwrap();
    assert_eq!(
        one["_meta"]["engram"],
        json!({"edges_omitted":0,"sessions_omitted":1})
    );
    let empty = call(
        &cfg,
        "engram_related",
        json!({"entity":"absent","force_gate":true}),
    )
    .unwrap();
    assert_eq!(empty["content"][0]["text"], "[]");
    assert!(empty.get("_meta").is_none());
}

#[test]
fn refresh_keeps_whole_warnings_within_the_json_budget() {
    let (dir, cfg) = dormant();
    let clean = call(&cfg, "engram_refresh", json!({})).unwrap();
    let clean: Value = serde_json::from_str(clean["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(clean["warnings"], json!([]));
    assert!(clean.get("warnings_omitted").is_none());
    let path = dir
        .path()
        .join("logs")
        .join("长".repeat(70))
        .join("名".repeat(70))
        .join("录".repeat(70));
    fs::create_dir_all(&path).unwrap();
    for i in 0..12 {
        fs::write(
            path.join(format!("rollout-invalid{i}.jsonl.zst")),
            "invalid zstd",
        )
        .unwrap();
    }
    let result = call(&cfg, "engram_refresh", json!({})).unwrap();
    assert_eq!(result["isError"], false);
    let text = result["content"][0]["text"].as_str().unwrap();
    let report: Value = serde_json::from_str(text).unwrap();
    assert!(est_tokens(text) <= 2000);
    let full: Value =
        serde_json::from_slice(&fs::read(dir.path().join("kb/_system/last_build.json")).unwrap())
            .unwrap();
    let warnings = report["warnings"].as_array().unwrap();
    let all = full["warnings"].as_array().unwrap();
    assert_eq!(report["files_failed"], 12);
    assert_eq!(report["gate"], full["gate"]);
    assert!(!warnings.is_empty() && warnings.len() < 10);
    assert_eq!(warnings, &all[..warnings.len()]);
    assert_eq!(report["warnings_omitted"], all.len() - warnings.len());
}

#[test]
fn refresh_reports_success_when_the_cached_gate_description_alone_exceeds_budget() {
    let (dir, cfg) = dormant();
    let path = dir.path().join("kb/_system/gate.json");
    let mut gate = load_gate(cfg.kb_root.as_ref()).unwrap();
    gate.reason = "说明".repeat(2500);
    fs::write(path, serde_json::to_vec(&gate).unwrap()).unwrap();
    let result = call(&cfg, "engram_refresh", json!({})).unwrap();
    assert_eq!(result["isError"], false);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(est_tokens(text) <= 2000);
    let report: Value = serde_json::from_str(text).unwrap();
    assert_eq!(report["sessions_total"], 1);
    assert_eq!(report["gate"]["status"], "dormant");
    assert_eq!(report["gate_details_omitted"], true);
}
