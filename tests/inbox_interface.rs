//! Inbox CLI and MCP must validate arguments before doing any gate wakeup.
use engram::config::Config;
use engram::mcp::{handle_rpc_checked, RpcError};
use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const CWD: &str = "/work/linden";

fn cli(dir: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_engram"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .args(["--config", "config.json"])
        .args(args)
        .output()
        .unwrap()
}

fn archive() -> (TempDir, Config) {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    let file = dir.path().join("config.json");
    let cfg = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
        "sources":[{"agent":"codex","root":src}],"gate":{"min_sessions":100}});
    fs::write(&file, cfg.to_string()).unwrap();
    session(
        &dir,
        "archive",
        1796083200,
        "LindenQueue 真机重启尚未验证。LindenQueue 音频播放验证通过。",
    );
    let out = cli(&dir, &["build"]);
    assert!(out.status.success(), "{out:?}");
    (dir, Config::load(Some(&file)).unwrap())
}

fn session(dir: &TempDir, id: &str, ts: u64, reply: &str) {
    let meta = json!({"type":"session_meta","timestamp":ts,
        "payload":{"session_id":id,"cwd":CWD}});
    let prompt = json!({"type":"response_item","timestamp":ts+1,
        "payload":{"type":"message","role":"user","content":"请核对 LindenQueue 的状态。"}});
    let answer = json!({"type":"response_item","timestamp":ts+2,
        "payload":{"type":"message","role":"assistant","phase":"final_answer","content":reply}});
    fs::write(
        dir.path().join(format!("sessions/rollout-{id}.jsonl")),
        format!("{meta}\n{prompt}\n{answer}\n"),
    )
    .unwrap();
}

fn invoke(cfg: &Config, name: &str, args: Value) -> Result<Value, RpcError> {
    handle_rpc_checked(
        cfg,
        cfg.kb_root.as_ref(),
        "tools/call",
        &json!({"name":name,"arguments":args}),
    )
}

fn inbox_json(dir: &TempDir, options: &[&str]) -> Value {
    let out = cli(
        dir,
        &[
            &["inbox", "--cwd", CWD, "--force-gate", "--json"][..],
            options,
        ]
        .concat(),
    );
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn inbox_needs_no_topic_and_does_not_bypass_the_gate() {
    let (dir, cfg) = archive();
    let denied = cli(&dir, &["inbox", "--json"]);
    assert_eq!(denied.status.code(), Some(3));
    let blocked: Value = serde_json::from_slice(&denied.stdout).unwrap();
    assert_eq!(blocked["status"], "dormant");
    assert_eq!(blocked["events"], json!([]));
    assert_eq!(blocked["items"], json!([]));
    let rpc = invoke(&cfg, "engram_inbox", json!({"cwd":CWD})).unwrap();
    let message = rpc["content"][0]["text"].as_str().unwrap();
    assert!(message.contains("[dormant]") && !message.contains("LindenQueue"));

    let out = cli(
        &dir,
        &[
            "inbox",
            "--cwd",
            CWD,
            "--deep",
            "--agent",
            "codex",
            "--since",
            "2026-01-01",
            "--state",
            "pending",
            "--limit",
            "64",
            "--force-gate",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let page = inbox_json(&dir, &[]);
    assert_eq!(page["coverage"]["view"], "active");
    let id = page["items"][0]["item_id"].as_str().unwrap();
    assert!(!id.is_empty() && !text.contains(id), "{text}");
    assert!(
        text.contains("真机重启") && !text.contains("音频播放"),
        "{text}"
    );
    let rpc = invoke(
        &cfg,
        "engram_inbox",
        json!({"cwd":CWD,"deep":true,"agent":"codex",
        "since":"2026-01-01","state":"pending","limit":64,"force_gate":true}),
    )
    .unwrap();
    assert_eq!(
        text.trim_end(),
        rpc["content"][0]["text"].as_str().unwrap().trim_end()
    );
}

#[test]
fn schema_and_invalid_parameters_are_scoped_to_the_inbox() {
    let (dir, cfg) = archive();
    let listed = handle_rpc_checked(&cfg, cfg.kb_root.as_ref(), "tools/list", &json!({})).unwrap();
    let inbox = listed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "engram_inbox")
        .unwrap();
    assert_eq!(inbox["annotations"]["readOnlyHint"], false);
    let schema = &inbox["inputSchema"];
    assert_eq!(schema["required"], json!(["cwd"]));
    assert_eq!(schema["additionalProperties"], false);
    let fields = &schema["properties"];
    assert_eq!(fields["query"]["type"], "string");
    assert_eq!(fields["query"]["minLength"], 1);
    assert_eq!(fields["query"]["maxLength"], 128);
    assert_eq!(fields["all_terms"]["type"], "boolean");
    assert_eq!(fields["any_term"]["type"], "boolean");
    assert!(fields.get("status").is_none());
    assert_eq!(fields["limit"]["maximum"], 64);
    assert_eq!(fields["max_tokens"]["maximum"], 6000);
    assert_eq!(fields["cursor"]["type"], "string");
    assert_eq!(
        fields["view"]["enum"],
        json!(["active", "marked", "review", "all", "changes"])
    );
    assert!(fields["view"].get("default").is_none());
    assert_eq!(fields["catch_up"]["type"], "boolean");
    assert_eq!(fields["reason"]["type"], "string");
    let reasons = fields["reason"]["enum"].as_array().unwrap();
    assert_eq!(reasons.len(), 5);
    for reason in ["new_item", "new_pending", "user_update", "updated", "due"] {
        assert!(reasons.contains(&json!(reason)));
    }
    for tool in listed["tools"].as_array().unwrap() {
        if tool["name"] != "engram_inbox" {
            let properties = &tool["inputSchema"]["properties"];
            assert!(properties.get("catch_up").is_none() && properties.get("reason").is_none());
            assert!(properties.get("all_terms").is_none());
            assert!(properties.get("any_term").is_none());
        }
    }
    for action in ["check", "later", "until", "ignore", "clear", "undo"] {
        assert!(fields.get(action).is_none());
        let args = json!({"cwd":CWD,(action):"arbitrary"});
        assert_eq!(invoke(&cfg, "engram_inbox", args).unwrap_err().code, -32602);
    }
    for flag in ["checkpoint", "undo_checkpoint", "since_last"] {
        assert!(fields.get(flag).is_none());
        let args = json!({"cwd":CWD,"view":"changes",(flag):true});
        assert_eq!(invoke(&cfg, "engram_inbox", args).unwrap_err().code, -32602);
    }
    assert_eq!(
        fields["state"]["enum"],
        json!([
            "pending",
            "changed",
            "reported_done",
            "uncertain",
            "verified",
            "decided"
        ])
    );

    let first = inbox_json(&dir, &[]);
    let id = first["items"][0]["item_id"].as_str().unwrap();
    let gate = dir.path().join("kb/_system/gate.json");
    let original = fs::read(&gate).unwrap();
    fs::write(dir.path().join("sessions/rollout-new.jsonl"), "{}\n").unwrap();
    for args in [
        json!({}),
        json!({"cwd":" "}),
        json!({"cwd":CWD,"filter_query":"unexpected"}),
        json!({"cwd":CWD,"query":null}),
        json!({"cwd":CWD,"query":false}),
        json!({"cwd":CWD,"query":" "}),
        json!({"cwd":CWD,"query":"启动\n重连"}),
        json!({"cwd":CWD,"query":"验".repeat(129)}),
        json!({"cwd":CWD,"all_terms":true}),
        json!({"cwd":CWD,"query":" ","all_terms":true}),
        json!({"cwd":CWD,"query":"真机 验证","all_terms":null}),
        json!({"cwd":CWD,"query":"真机 验证","all_terms":1}),
        json!({"cwd":CWD,"query":"真机 验证","all_terms":"true"}),
        json!({"cwd":CWD,"query":"真机 验证","all_terms":true,"check":id}),
        json!({"cwd":CWD,"any_term":true}),
        json!({"cwd":CWD,"query":" ","any_term":true}),
        json!({"cwd":CWD,"query":"真机 验证","any_term":null}),
        json!({"cwd":CWD,"query":"真机 验证","any_term":1}),
        json!({"cwd":CWD,"query":"真机 验证","any_term":"true"}),
        json!({"cwd":CWD,"query":"真机 验证","any_term":true,"all_terms":true}),
        json!({"cwd":CWD,"query":"真机 验证","any_term":true,"check":id}),
        json!({"cwd":CWD,"status":true}),
        json!({"cwd":CWD,"state":"done"}),
        json!({"cwd":CWD,"state":null}),
        json!({"cwd":CWD,"state":false}),
        json!({"cwd":CWD,"view":false}),
        json!({"cwd":CWD,"view":null}),
        json!({"cwd":CWD,"view":" "}),
        json!({"cwd":CWD,"view":"unknown"}),
        json!({"cwd":CWD,"catch_up":null}),
        json!({"cwd":CWD,"catch_up":"true"}),
        json!({"cwd":CWD,"catch_up":1}),
        json!({"cwd":CWD,"reason":null}),
        json!({"cwd":CWD,"reason":false}),
        json!({"cwd":CWD,"reason":"pending"}),
        json!({"cwd":CWD,"reason":" "}),
        json!({"cwd":CWD,"view":"active","catch_up":true}),
        json!({"cwd":CWD,"view":"review","reason":"due"}),
        json!({"cwd":CWD,"catch_up":true,"checkpoint":true}),
        json!({"cwd":CWD,"catch_up":true,"check":id}),
        json!({"cwd":CWD,"cursor":"invalid"}),
        json!({"cwd":CWD,"limit":65}),
        json!({"cwd":CWD,"limit":0}),
        json!({"cwd":CWD,"max_tokens":0}),
        json!({"cwd":CWD,"since":"bad"}),
        json!({"cwd":CWD,"deep":"yes"}),
    ] {
        assert_eq!(invoke(&cfg, "engram_inbox", args).unwrap_err().code, -32602);
    }
    for tool in ["engram_context", "engram_decisions"] {
        let args = json!({"cwd":CWD,"query":"LindenQueue","state":"pending"});
        assert_eq!(invoke(&cfg, tool, args).unwrap_err().code, -32602);
        let args = json!({"cwd":CWD,"query":"LindenQueue","view":"active"});
        assert_eq!(invoke(&cfg, tool, args).unwrap_err().code, -32602);
        let args = json!({"cwd":CWD,"query":"LindenQueue","catch_up":true});
        assert_eq!(invoke(&cfg, tool, args).unwrap_err().code, -32602);
        let args = json!({"cwd":CWD,"query":"LindenQueue","reason":"due"});
        assert_eq!(invoke(&cfg, tool, args).unwrap_err().code, -32602);
        let args = json!({"cwd":CWD,"query":"真机 验证","all_terms":true});
        assert_eq!(invoke(&cfg, tool, args).unwrap_err().code, -32602);
        let args = json!({"cwd":CWD,"query":"真机 验证","any_term":true});
        assert_eq!(invoke(&cfg, tool, args).unwrap_err().code, -32602);
    }
    for flags in [
        &["inbox", "unexpected"][..],
        &["inbox", "--all-terms"],
        &["inbox", "--any-term"],
        &["inbox", "--query", " ", "--any-term"],
        &["inbox", "--query", "真机 验证", "--any-term", "--all-terms"],
        &["inbox", "--state", "done"],
        &["inbox", "--limit", "65"],
        &["inbox", "--cursor", "invalid"],
        &["inbox", "--max-tokens", "0"],
        &["inbox", "--cwd", " "],
        &["inbox", "--since", "bad"],
        &["inbox", "--status"],
        &["inbox", "--reason", "verified"],
        &["inbox", "--reason", "new_item", "--view", "marked"],
        &["inbox", "--catch-up", "--view", "active"],
        &["inbox", "--catch-up", "--view", "all"],
        &["inbox", "--catch-up", "--checkpoint"],
        &["inbox", "--catch-up", "--undo-checkpoint"],
        &["inbox", "--reason", "new_item", "--check", id],
        &["inbox", "--reason", "due", "--checkpoint"],
        &["inbox", "--reason", "updated", "--undo-checkpoint"],
    ] {
        let code = cli(&dir, flags).status.code();
        assert!(matches!(code, Some(1 | 2)), "{flags:?} yielded {code:?}");
    }
    for flags in [
        &["inbox", "--view", "invalid"][..],
        &["inbox", "--ignore", "invalid"],
        &["inbox", "--later", id],
        &["inbox", "--until", "7d"],
        &["inbox", "--later", id, "--until", "yesterday"],
        &["inbox", "--later", id, "--until", "2001-01-01T00:00:00Z"],
        &["inbox", "--check", id, "--ignore", id],
        &["inbox", "--ignore", id, "--clear", id],
        &["inbox", "--later", id, "--until", "7d", "--undo", id],
        &["inbox", "--check", id, "--state", "pending"],
        &["inbox", "--ignore", id, "--view", "active"],
        &["inbox", "--clear", id, "--max-tokens", "300"],
        &["inbox", "--since-last", "--view", "changes"],
        &["inbox", "--since-last", "--check", id],
        &["inbox", "--checkpoint", "--undo-checkpoint"],
        &["inbox", "--checkpoint", "--ignore", id],
        &["inbox", "--undo-checkpoint", "--undo", id],
        &["inbox", "--checkpoint", "--state", "pending"],
        &["inbox", "--undo-checkpoint", "--view", "all"],
        &["inbox", "--checkpoint", "--since-last"],
        &["inbox", "--undo-checkpoint", "--max-tokens", "300"],
        &[
            "inbox",
            "--checkpoint",
            "--cursor",
            "p1-00000001-000000000000000000000000",
        ],
        &[
            "inbox",
            "--undo",
            id,
            "--cursor",
            "p1-00000001-000000000000000000000000",
        ],
    ] {
        let out = cli(&dir, flags);
        assert_eq!(out.status.code(), Some(2), "{flags:?} yielded {out:?}");
    }
    assert_eq!(fs::read(gate).unwrap(), original);
}

#[test]
fn only_explicit_gated_cli_actions_advance_or_undo_the_inbox_checkpoint() {
    let (dir, cfg) = archive();
    let blocked = |action| {
        let out = cli(&dir, &["inbox", "--cwd", CWD, action, "--json"]);
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(receipt["status"], "dormant");
    };
    let read_changes = |visible| {
        let args = json!({"cwd":CWD,"force_gate":true,"view":"changes","state":"pending"});
        let rpc = invoke(&cfg, "engram_inbox", args).unwrap();
        let text = rpc["content"][0]["text"].as_str().unwrap();
        assert_eq!(text.contains("真机重启"), visible, "{text}");
        assert!(!text.contains("音频播放"));
        for view in [&["--since-last"][..], &["--view", "changes"]] {
            let out = cli(
                &dir,
                &[
                    &["inbox", "--cwd", CWD, "--force-gate", "--state", "pending"][..],
                    view,
                ]
                .concat(),
            );
            assert!(out.status.success(), "{out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim_end(),
                text.trim_end()
            );
        }
    };

    blocked("--checkpoint");
    read_changes(true);
    let saved = inbox_json(&dir, &["--checkpoint"]);
    assert_eq!(saved["has_checkpoint"], true);
    assert_eq!(saved["changed"], true);
    assert_eq!(saved["can_undo"], true);
    assert!(saved["saved_at"].is_i64());
    blocked("--undo-checkpoint");
    read_changes(false);
    assert_eq!(inbox_json(&dir, &[])["items"].as_array().unwrap().len(), 1);
    let restored = inbox_json(&dir, &["--undo-checkpoint"]);
    assert_eq!(restored["has_checkpoint"], false);
    assert_eq!(restored["changed"], true);
    assert_eq!(restored["can_undo"], false);
    read_changes(true);
}

#[test]
fn catch_up_requires_session_fingerprints_for_the_same_scope_without_saving() {
    let (dir, cfg) = archive();
    let path = dir.path().join("kb/_system/inbox-checkpoints.json");
    let rejected = |limit: u8| {
        let out = cli(
            &dir,
            &[
                "inbox",
                "--cwd",
                CWD,
                "--force-gate",
                "--catch-up",
                "--limit",
                &limit.to_string(),
            ],
        );
        assert!(!out.status.success(), "{out:?}");
        let args = json!({"cwd":CWD,"force_gate":true,"catch_up":true,"limit":limit});
        let rpc = invoke(&cfg, "engram_inbox", args).unwrap();
        assert_eq!(rpc["isError"], true, "{rpc}");
    };
    rejected(24);
    assert!(!path.exists());
    inbox_json(&dir, &["--checkpoint"]);
    let original = fs::read(&path).unwrap();
    rejected(64);
    assert_eq!(fs::read(&path).unwrap(), original);

    let mut legacy: Value = serde_json::from_slice(&original).unwrap();
    let current = legacy["entries"][0]["current"].as_object_mut().unwrap();
    assert!(current.remove("sessions").is_some());
    let bytes = serde_json::to_vec(&legacy).unwrap();
    fs::write(&path, &bytes).unwrap();
    rejected(24);
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn catch_up_and_change_reason_match_across_cli_and_mcp_and_bind_the_cursor() {
    let (dir, cfg) = archive();
    inbox_json(&dir, &["--checkpoint"]);
    let path = dir.path().join("kb/_system/inbox-checkpoints.json");
    let saved = fs::read(&path).unwrap();
    let additions = (0..20)
        .map(|i| format!("LindenQueue 组件{i}真机重启尚未验证。"))
        .collect::<String>();
    session(&dir, "updates", 1796083300, &additions);
    let built = cli(&dir, &["build"]);
    assert!(built.status.success(), "{built:?}");

    let options = ["--catch-up", "--reason", "new_item", "--max-tokens", "600"];
    let first = inbox_json(&dir, &options);
    assert_eq!(first["coverage"]["view"], "changes");
    assert_eq!(first["coverage"]["catch_up"], true);
    assert_eq!(first["coverage"]["reason"], "new_item");
    assert_eq!(first["coverage"]["total_items"], 20);
    let left = 20 - first["items"].as_array().unwrap().len();
    assert_eq!(first["coverage"]["remaining_items"], left);
    let cursor = first["next_cursor"].as_str().unwrap();
    let args =
        json!({"cwd":CWD,"force_gate":true,"catch_up":true,"reason":"new_item","max_tokens":600});
    let rpc = invoke(&cfg, "engram_inbox", args.clone()).unwrap();
    let expected = rpc["content"][0]["text"].as_str().unwrap().trim_end();
    assert!(expected.contains(cursor) && expected.contains("组件"));
    for view in [&[][..], &["--since-last"], &["--view", "changes"]] {
        let flags = [&["inbox", "--cwd", CWD, "--force-gate"][..], view, &options].concat();
        let out = cli(&dir, &flags);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim_end(), expected);
    }
    let mut explicit = args;
    explicit["view"] = json!("changes");
    assert_eq!(invoke(&cfg, "engram_inbox", explicit).unwrap(), rpc);
    assert_eq!(inbox_json(&dir, &["--reason", "due"])["items"], json!([]));
    let next = inbox_json(&dir, &[&options[..], &["--cursor", cursor]].concat());
    assert_eq!(
        next["coverage"]["remaining_items"],
        left - next["items"].as_array().unwrap().len()
    );
    assert_ne!(next["items"][0]["item_id"], first["items"][0]["item_id"]);

    // The same 20 rows match each request. Dropping either option must
    // invalidate the cursor even when the displayed evidence is identical.
    for (remove, flags) in [
        ("reason", &["--catch-up"][..]),
        ("catch_up", &["--reason", "new_item"]),
    ] {
        let all = inbox_json(&dir, flags);
        assert_eq!(all["coverage"]["view"], "changes");
        assert_eq!(all["coverage"]["total_items"], 20);
        let out = cli(
            &dir,
            &[
                &["inbox", "--cwd", CWD, "--force-gate"][..],
                flags,
                &["--cursor", cursor],
            ]
            .concat(),
        );
        assert!(!out.status.success(), "{out:?}");
        let mut stale = json!({"cwd":CWD,"force_gate":true,"catch_up":true,"reason":"new_item","cursor":cursor});
        stale.as_object_mut().unwrap().remove(remove);
        let rpc = invoke(&cfg, "engram_inbox", stale).unwrap();
        assert_eq!(rpc["isError"], true, "{rpc}");
    }
    assert_eq!(fs::read(&path).unwrap(), saved);
    let id = first["items"][0]["item_id"].as_str().unwrap();
    let updated = inbox_json(&dir, &["--catch-up", "--check", id]);
    assert_eq!(updated["item_id"], id);
    assert_eq!(updated["hidden"], true);
    assert_eq!(fs::read(&path).unwrap(), saved);
}

#[test]
fn personal_marks_change_the_read_view_without_changing_archived_status() {
    let (dir, cfg) = archive();
    let first = inbox_json(&dir, &[]);
    let id = first["items"][0]["item_id"].as_str().unwrap();
    let next_week = (chrono::Utc::now() + chrono::Duration::days(7)).to_rfc3339();
    for until in ["7d", &next_week] {
        let blocked = cli(
            &dir,
            &[
                "inbox", "--cwd", CWD, "--later", id, "--until", until, "--json",
            ],
        );
        assert_eq!(blocked.status.code(), Some(3), "{blocked:?}");
    }
    let updated = inbox_json(
        &dir,
        &[
            "--agent",
            "codex",
            "--deep",
            "--limit",
            "64",
            "--since",
            "2026-01-01",
            "--check",
            id,
        ],
    );
    assert_eq!(updated["item_id"], id);
    assert_eq!(inbox_json(&dir, &[])["items"], json!([]));
    let marked = inbox_json(&dir, &["--view", "marked", "--state", "pending"]);
    assert_eq!(marked["items"][0]["item_id"], id);
    assert_eq!(marked["items"][0]["status"], "pending");
    assert_eq!(marked["items"][0]["hidden"], true);
    assert_eq!(marked["items"][0]["can_undo"], true);
    for view in ["active", "marked", "review", "all"] {
        let out = cli(
            &dir,
            &["inbox", "--cwd", CWD, "--force-gate", "--view", view],
        );
        assert!(out.status.success(), "{out:?}");
        let args = json!({"cwd":CWD,"view":view,"force_gate":true});
        let rpc = invoke(&cfg, "engram_inbox", args).unwrap();
        let text = rpc["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            text.trim_end(),
            String::from_utf8_lossy(&out.stdout).trim_end()
        );
        assert_eq!(text.contains("真机重启"), matches!(view, "marked" | "all"));
        assert_eq!(text.contains("音频播放"), view == "all");
        assert_eq!(
            text.contains("个人已核实"),
            matches!(view, "marked" | "all")
        );
        assert!(!text.contains(id));
    }
    let undo = cli(&dir, &["inbox", "--cwd", CWD, "--force-gate", "--undo", id]);
    assert!(undo.status.success(), "{undo:?}");
    let receipt = String::from_utf8(undo.stdout).unwrap();
    assert!(
        receipt.contains("已撤销上次操作") && receipt.contains(id),
        "{receipt}"
    );
    assert_eq!(inbox_json(&dir, &[])["items"][0]["item_id"], id);
}
