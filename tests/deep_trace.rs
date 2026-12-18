use engram::config::Config;
use engram::extract::est_tokens;
use engram::mcp::handle_rpc_checked;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const CWD: &str = "/work/falcon";
const TOPIC: &str = "FalconLift";

fn cli(dir: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_engram"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .args(["--config", "config.json"])
        .args(args)
        .output()
        .unwrap()
}

fn archive() -> TempDir {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    let cfg = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
        "sources":[{"agent":"codex","root":src}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
    fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();
    // All sessions fit the deep budget. The same sessions exceed 2000 tokens.
    for i in 0..12 {
        let start = 1_796_083_200_u64 + i * 100;
        let id = format!("run{i}");
        let meta = json!({"type":"session_meta","timestamp":start,
            "payload":{"session_id":id,"cwd":CWD}});
        let mut lines = format!("{meta}\n");
        for (n, (role, text)) in [
            ("user", "请核对 FalconLift 的自动唤醒设置。"),
            ("assistant", "最终决定，FalconLift 默认开启自动唤醒。"),
            ("user", "请检查 FalconLift 的队列顺序和自动唤醒。"),
            ("assistant", "FalconLift 队列顺序和自动唤醒测试通过。"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut payload =
                json!({"type":"message","role":role,"content":format!("第{i}轮 {text}")});
            if role == "assistant" {
                payload["phase"] = json!("final_answer");
            }
            lines.push_str(&format!(
                "{}\n",
                json!({"type":"response_item",
                "timestamp":start+n as u64+1,"payload":payload})
            ));
        }
        fs::write(src.join(format!("rollout-{id}.jsonl")), lines).unwrap();
    }
    let out = cli(&dir, &["build"]);
    assert!(out.status.success(), "{out:?}");
    dir
}

fn decisions(dir: &TempDir, options: &[&str]) -> String {
    let out = cli(
        dir,
        &[&["decisions", TOPIC, "--cwd", CWD][..], options].concat(),
    );
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn deep_expands_both_defaults_and_honors_independent_overrides() {
    let dir = archive();
    let cfg = Config::load(Some(&dir.path().join("config.json"))).unwrap();
    let kb = dir.path().join("kb");
    let report = |args: &[&str]| -> Value {
        serde_json::from_str(&decisions(&dir, &[args, &["--json"]].concat())).unwrap()
    };
    let sessions = |value: &Value| {
        value["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| &e["session_id"])
            .collect::<HashSet<_>>()
            .len()
    };
    let normal = report(&[]);
    let deep = report(&["--deep"]);
    assert_eq!(sessions(&normal), 6);
    assert_eq!(sessions(&deep), 12);
    assert_eq!(deep["truncated"], false);
    assert_eq!(
        deep["events"],
        report(&["--limit", "12", "--max-tokens", "6000"])["events"]
    );
    assert_eq!(
        normal["events"],
        report(&["--deep", "--limit", "6"])["events"]
    );
    let limited = report(&["--limit", "12"]);
    assert_eq!(limited["truncated"], true);
    assert_eq!(report(&["--deep", "--limit", "12"])["truncated"], false);
    assert_eq!(
        limited["events"],
        report(&["--deep", "--max-tokens", "2000"])["events"]
    );
    for (flags, mut args) in [
        (&["--deep"][..], json!({"deep":true})),
        (&["--deep", "--limit", "2"], json!({"deep":true,"limit":2})),
        (
            &["--deep", "--max-tokens", "2000"],
            json!({"deep":true,"max_tokens":2000}),
        ),
        (&[], json!({"deep":false})),
    ] {
        args["query"] = json!(TOPIC);
        args["cwd"] = json!(CWD);
        let result = handle_rpc_checked(
            &cfg,
            &kb,
            "tools/call",
            &json!({"name":"engram_decisions","arguments":args}),
        )
        .unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        assert_eq!(text.trim_end(), decisions(&dir, flags).trim_end());
        if flags == ["--deep"] {
            assert!((2001..=6000).contains(&est_tokens(text)));
        }
    }
}

#[test]
fn decision_evaluation_respects_per_case_depth_and_budget() {
    let dir = archive();
    let required = (0..12)
        .map(|i| {
            json!({
                "session_id":format!("codex:run{i}"),
                "kind":"decision","text":"默认开启自动唤醒"
            })
        })
        .collect::<Vec<_>>();
    let cases = [
        json!({}),
        json!({"deep":true}),
        json!({"deep":true,"limit":2}),
        json!({"deep":true,"max_tokens":1}),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, mut c)| {
        c["id"] = json!(format!("q{i}"));
        c["query"] = json!(TOPIC);
        c["cwd"] = json!(CWD);
        c["required"] = json!(required);
        c
    })
    .collect::<Vec<_>>();
    let suite = json!({"version":1,"cases":cases});
    fs::write(dir.path().join("suite.json"), suite.to_string()).unwrap();
    let out = cli(&dir, &["eval", "suite.json", "--decisions", "--json"]);
    assert!(out.status.success(), "{out:?}");
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    let rows = &data["cases"];
    assert_eq!(rows[0]["not_selected"], 6);
    assert_eq!(rows[1]["outcome"], "ok");
    assert_eq!(rows[2]["not_selected"], 10);
    assert_eq!(rows[3]["not_shown"], 12);
    assert_eq!(rows[3]["truncated"], true);
}

#[test]
fn invalid_depth_and_context_options_are_rejected() {
    let dir = archive();
    let cfg = Config::load(Some(&dir.path().join("config.json"))).unwrap();
    let kb = dir.path().join("kb");
    let schema = handle_rpc_checked(&cfg, &kb, "tools/list", &json!({})).unwrap();
    let tools = schema["tools"].as_array().unwrap();
    let deep = |name: &str| {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        &tool["inputSchema"]["properties"]["deep"]
    };
    assert_eq!(deep("engram_decisions")["type"], "boolean");
    assert!(deep("engram_context").is_null());
    for (name, deep) in [
        ("engram_context", json!(false)),
        ("engram_decisions", json!("true")),
    ] {
        let bad = json!({"name":name,"arguments":{"query":TOPIC,"cwd":CWD,"deep":deep}});
        assert_eq!(
            handle_rpc_checked(&cfg, &kb, "tools/call", &bad)
                .unwrap_err()
                .code,
            -32602
        );
    }
    for args in [
        &["context", "--deep"][..],
        &["decisions", TOPIC, "--deep", "--limit", "13"],
        &["decisions", TOPIC, "--deep", "--max-tokens", "0"],
    ] {
        assert!(!cli(&dir, args).status.success(), "{args:?}");
    }
    let suite = json!({"version":1,"cases":[{
        "id":"bad","query":TOPIC,"cwd":CWD,"deep":"yes","no_answer":true
    }]});
    fs::write(dir.path().join("suite.json"), suite.to_string()).unwrap();
    assert!(!cli(&dir, &["eval", "suite.json", "--decisions"])
        .status
        .success());
}
