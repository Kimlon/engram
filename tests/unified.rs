use engram::builder::{has_unindexed_changes, run_build, BuildOptions};
use engram::config::Config;
use engram::extract::est_tokens;
use engram::mcp::{handle_rpc_checked, RpcError};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

struct Archive {
    dir: TempDir,
    cwd: PathBuf,
    cfg: Config,
}

fn session(dir: &Path, id: &str, cwd: &Path, reply: &str) {
    let meta = json!({"type":"session_meta","timestamp":1796083200,
        "payload":{"session_id":id,"cwd":cwd}});
    let prompt = json!({"type":"response_item","timestamp":1796083201,
        "payload":{"type":"message","role":"user","content":"请确认 CedarBoard 的默认值。"}});
    let answer = json!({"type":"response_item","timestamp":1796083202,
        "payload":{"type":"message","role":"assistant","phase":"final_answer","content":reply}});
    fs::write(
        dir.join(format!("sessions/rollout-{id}.jsonl")),
        format!("{meta}\n{prompt}\n{answer}\n"),
    )
    .unwrap();
}

impl Archive {
    fn new(active: bool) -> Self {
        let dir = TempDir::new().unwrap();
        let cwd = dir.path().join("app");
        fs::create_dir(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        fs::create_dir(dir.path().join("sessions")).unwrap();
        session(
            dir.path(),
            "inside",
            &cwd,
            "最终决定，CedarBoard 默认关闭。CedarBoard 真机重启尚未验证。",
        );
        session(
            dir.path(),
            "outside",
            &cwd.with_file_name("app-extra"),
            "最终决定，CedarBoard 默认开启。CedarBoard 真机重启 outside_only 尚未验证。",
        );
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":dir.path().join("kb"),"sources_only":true,
            "sources":[{"agent":"codex","root":dir.path().join("sessions")}],
            "workspace_aliases":{"cedar":[cwd]},
            "gate":{"min_sessions":if active {1}else{100},"min_compression":0,"min_payoff":0}
        }))
        .unwrap();
        cfg.save(Some(&dir.path().join("config.json"))).unwrap();
        let build = run_build(&cfg, Path::new(&cfg.kb_root), &BuildOptions::default()).unwrap();
        assert_eq!(build.gate.status, if active { "active" } else { "dormant" });
        Self { dir, cwd, cfg }
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(&self.cwd)
            .arg("--config")
            .arg(self.dir.path().join("config.json"))
            .args(args)
            .output()
            .unwrap()
    }

    fn call(&self, args: Value) -> Result<Value, RpcError> {
        handle_rpc_checked(
            &self.cfg,
            self.cfg.kb_root.as_ref(),
            "tools/call",
            &json!({"name":"engram_recall","arguments":args}),
        )
    }

    fn text(&self, args: Value) -> String {
        let out = self.call(args).unwrap();
        assert_ne!(out["isError"], true, "{out}");
        out["content"][0]["text"].as_str().unwrap().to_owned()
    }
}

#[test]
fn bilingual_questions_and_explicit_overrides_choose_one_scoped_route() {
    let a = Archive::new(true);
    for (query, intent, expected, marker) in [
        ("", "auto", "resume", "默认关闭"),
        ("继续上次的工作", "auto", "resume", "默认关闭"),
        ("Resume work", "auto", "resume", "默认关闭"),
        ("为什么选择 CedarBoard？", "auto", "decisions", "默认关闭"),
        ("Why CedarBoard?", "auto", "decisions", "默认关闭"),
        (
            "CedarBoard 后来改成了什么？",
            "auto",
            "decisions",
            "默认关闭",
        ),
        (
            "CedarBoard 上次验证结果怎么样？",
            "auto",
            "decisions",
            "默认关闭",
        ),
        ("Out of memory", "auto", "search", "历史检索"),
        ("还有什么没做？", "auto", "inbox", "真机重启"),
        ("Open tasks", "auto", "inbox", "真机重启"),
        ("真机重启", "auto", "search", "真机重启"),
        ("CedarBoard", "auto", "search", "CedarBoard"),
        ("CedarBoard", "resume", "resume", "默认关闭"),
        ("CedarBoard", "decisions", "decisions", "默认关闭"),
        ("真机", "inbox", "inbox", "真机重启"),
        ("CedarBoard", "search", "search", "CedarBoard"),
        ("待办", "search", "search", "历史检索"),
        ("todo_cache", "auto", "search", "历史检索"),
    ] {
        let mut args = vec!["recall", "--json"];
        let mut params = json!({"cwd":"cedar"});
        if !query.is_empty() {
            args.push(query);
            params["query"] = json!(query);
        }
        if intent != "auto" {
            args.extend(["--intent", intent]);
            params["intent"] = json!(intent);
        }
        let out = a.cli(&args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["intent"], expected, "{query}");
        let text = a.text(params);
        assert_eq!(answer["text"], text, "{query}");
        assert!(text.contains(marker), "{query}: {text}");
        assert!(
            !text.contains("outside_only")
                && !text.contains("默认开启")
                && !text.contains("codex:outside"),
            "{text}"
        );
    }
}

#[test]
fn all_routes_respect_tiny_budgets_and_never_broaden_empty_results() {
    let a = Archive::new(true);
    for intent in ["resume", "decisions", "inbox", "search"] {
        let miss = a.text(json!({"cwd":a.cwd,"query":"outside_only","intent":intent}));
        assert!(
            !miss.contains("codex:outside") && !miss.contains("默认开启"),
            "{miss}"
        );
        for budget in [1, 12, 40, 120, 500] {
            let text = a.text(
                json!({"cwd":a.cwd,"intent":intent,"query":"CedarBoard","max_tokens":budget}),
            );
            assert!(
                !text.is_empty() && est_tokens(&text) <= budget,
                "{intent} {budget}: {text}"
            );
        }
        let bad = json!({"cwd":a.cwd,"intent":intent,"query":"真机 不匹配","any_term":true});
        assert_eq!(a.call(bad).unwrap_err().code, -32602);
    }
    // A missing phrase stays missing, even though the dedicated inbox can
    // retrieve the same evidence when the user explicitly opts into any term.
    for args in [
        json!({"cwd":a.cwd,"query":"待办 真机 不匹配"}),
        json!({"cwd":a.cwd,"intent":"inbox","query":"真机 不匹配"}),
    ] {
        let text = a.text(args);
        assert!(
            text.contains("未命中") && !text.contains("真机重启"),
            "{text}"
        );
    }
    let any = a.cli(&["inbox", "--query", "真机 不匹配", "--any-term", "--summary"]);
    assert!(
        any.status.success() && String::from_utf8_lossy(&any.stdout).contains("真机重启"),
        "{any:?}"
    );
}

#[test]
fn dormant_gate_blocks_all_routes_unless_explicitly_overridden() {
    let a = Archive::new(false);
    for intent in ["auto", "resume", "decisions", "inbox", "search"] {
        let blocked = a.cli(&["recall", "CedarBoard", "--intent", intent, "--json"]);
        assert_eq!(blocked.status.code(), Some(3));
        let result: Value = serde_json::from_slice(&blocked.stdout).unwrap();
        assert_eq!(result["status"], "dormant");
        let message = a.text(json!({"cwd":a.cwd,"query":"CedarBoard","intent":intent}));
        assert!(
            message.contains("[dormant]") && !message.contains("默认关闭"),
            "{message}"
        );
    }
    let forced = a.cli(&["recall", "--force-gate"]);
    assert!(forced.status.success());
    let text = a.text(json!({"cwd":"cedar","force_gate":true}));
    assert!(text.contains("默认关闭"), "{text}");
    assert_eq!(
        text.trim_end(),
        String::from_utf8_lossy(&forced.stdout).trim_end()
    );
}

#[test]
fn invalid_requests_are_rejected_before_any_dormant_refresh() {
    let a = Archive::new(false);
    session(
        a.dir.path(),
        "pending",
        &a.cwd,
        "CedarBoard 有未索引的会话。",
    );
    let pending = || has_unindexed_changes(&a.cfg, a.cfg.kb_root.as_ref()).unwrap();
    assert!(pending());
    for params in [
        json!({}),
        json!({"cwd":" "}),
        json!({"cwd":"."}),
        json!({"cwd":"./app"}),
        json!({"cwd":"undeclared"}),
        json!({"cwd":"cedar","intent":"missing"}),
        json!({"cwd":"cedar","intent":"decisions"}),
        json!({"cwd":"cedar","query":"为什么？"}),
        json!({"cwd":"cedar","intent":"search","query":" "}),
        json!({"cwd":"cedar","query":false}),
        json!({"cwd":"cedar","query":"a".repeat(513)}),
        json!({"cwd":"cedar","intent":"inbox","query":"测".repeat(129)}),
        json!({"cwd":"cedar","max_tokens":0}),
        json!({"cwd":"cedar","force_gate":"true"}),
        json!({"cwd":"cedar","any_term":false}),
    ] {
        assert_eq!(a.call(params.clone()).unwrap_err().code, -32602, "{params}");
    }
    for args in [
        &["recall", "--intent", "decisions"][..],
        &["recall", "--intent", "search"],
        &["recall", "--intent", "invalid"],
        &["recall", "--max-tokens", "0"],
        &["recall", "待办", "--any-term"],
    ] {
        let output = a.cli(args);
        assert!(
            !output.status.success() && output.status.code() != Some(3),
            "{args:?}"
        );
    }
    assert!(pending());
}
