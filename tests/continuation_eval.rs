//! Replay a private synthetic decision suite within one page and across pages.
use engram::config::Config;
use engram::mcp::handle_rpc_checked;
use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const CWD: &str = "/work/kestrel";
const TOPIC: &str = "KestrelGauge";
const CHECKS: usize = 16;
const BUDGET: usize = 400;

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
    let start = 1_796_083_200_usize;
    let meta = json!({"type":"session_meta","timestamp":start,
        "payload":{"session_id":"lab","cwd":CWD}});
    let mut lines = format!("{meta}\n");
    for i in 0..CHECKS {
        let prompt = json!({"type":"response_item","timestamp":start+i*2+1,
            "payload":{"type":"message","role":"user","content":format!("请核对 {TOPIC} 校验点{i:02}。")}});
        let answer = json!({"type":"response_item","timestamp":start+i*2+2,
            "payload":{"type":"message","role":"assistant","phase":"final_answer",
                "content":format!("{TOPIC} 校验点{i:02} 测试通过。")}});
        lines.push_str(&format!("{prompt}\n{answer}\n"));
    }
    fs::write(src.join("rollout-lab.jsonl"), lines).unwrap();
    let out = cli(&dir, &["build"]);
    assert!(out.status.success(), "{out:?}");
    dir
}

fn evaluate(dir: &TempDir, all_pages: bool) -> Value {
    let mut args = vec!["eval", "suite.json", "--decisions", "--strict", "--json"];
    if all_pages {
        args.push("--all-pages");
    }
    let out = cli(dir, &args);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    for bytes in [&out.stdout, &out.stderr] {
        let text = String::from_utf8_lossy(bytes);
        for private in [TOPIC, CWD, "codex:", "校验点", "next_cursor", "@ char"] {
            assert!(
                !text.contains(private),
                "private evidence in evaluation output"
            );
        }
    }
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["all_pages"], all_pages);
    let rows = report["cases"].as_array().unwrap();
    let pages: u64 = rows.iter().map(|r| r["pages"].as_u64().unwrap()).sum();
    let summary = &report["summary"];
    assert_eq!(summary["pages"], pages);
    assert_eq!(summary["references"], summary["verified"]);
    assert_eq!(summary["mcp_decisions_scope"], "first_page");
    assert_eq!(summary["mcp_decisions_ms"]["samples"], rows.len());
    report
}

#[test]
fn all_pages_checks_chronology_and_late_forbidden_evidence_without_leaks() {
    let dir = archive();
    let out = cli(
        &dir,
        &[
            "decisions",
            TOPIC,
            "--cwd",
            CWD,
            "--max-tokens",
            &BUDGET.to_string(),
            "--json",
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let page: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(page["next_cursor"].is_string());
    let events = page["events"].as_array().unwrap();
    let required: Vec<_> = (0..CHECKS)
        .map(|i| {
            json!({
                "session_id":"codex:lab","kind":"verification","role":"assistant",
                "index":i,"text":format!("校验点{i:02} 测试通过")
            })
        })
        .collect();
    // Find a check absent from the first page without assuming a particular ranking.
    let (shown, omitted): (Vec<_>, Vec<_>) = required.iter().partition(|r| {
        events
            .iter()
            .any(|e| e["kind"] == r["kind"] && e["origin"]["index"] == r["index"])
    });
    assert!(!shown.is_empty());
    let hidden = omitted.first().unwrap();
    let reversed: Vec<_> = required.iter().rev().collect();
    let mut cases = json!([
        {"id":"f1","required":required,"ordered":true},
        {"id":"f2","required":reversed,"ordered":true},
        {"id":"f3","required":shown,"forbidden":[hidden]},
        {"id":"f4","required":[hidden],"expected_status":"verified"},
        {"id":"f5","required":[hidden],"max_tokens":1}
    ]);
    for case in cases.as_array_mut().unwrap() {
        case["cwd"] = json!(CWD);
        case["query"] = json!(TOPIC);
        if case.get("max_tokens").is_none() {
            case["max_tokens"] = json!(BUDGET);
        }
    }
    let suite = json!({"version":1,"cases":cases});
    fs::write(dir.path().join("suite.json"), suite.to_string()).unwrap();
    let first = evaluate(&dir, false);
    assert_eq!(first["cases"][0]["outcome"], "missing_evidence");
    assert_eq!(first["cases"][2]["outcome"], "incomplete");
    assert_eq!(first["cases"][0]["pages"], 1);
    let all = evaluate(&dir, true);
    let rows = &all["cases"];
    assert_eq!(rows[0]["outcome"], "ok", "{all}");
    assert_eq!(rows[0]["matched"], CHECKS);
    assert!(rows[0]["pages"].as_u64().unwrap() > 1);
    assert_eq!(rows[0]["truncated"], false);
    assert_eq!(rows[1]["outcome"], "unconfirmed_order");
    assert_eq!(rows[2]["outcome"], "forbidden");
    assert_eq!(rows[2]["forbidden_hits"], 1);
    assert_eq!(rows[3]["outcome"], "ok");
    assert!(rows[3]["pages"].as_u64().unwrap() > 1);
    assert_eq!(rows[4]["outcome"], "incomplete");
    assert_eq!(rows[4]["truncated"], true);
}

#[test]
fn invalid_continuation_options_are_rejected_before_gate_wakeup() {
    let dir = archive();
    let cfg = Config::load(Some(&dir.path().join("config.json"))).unwrap();
    let kb = dir.path().join("kb");
    let gate = kb.join("_system/gate.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&gate).unwrap()).unwrap();
    state["status"] = json!("dormant");
    let raw = state.to_string();
    fs::write(&gate, &raw).unwrap();
    fs::write(dir.path().join("sessions/rollout-new.jsonl"), "{}\n").unwrap();
    for flags in [
        &["eval", "suite.json", "--all-pages"][..],
        &["decisions", TOPIC, "--cursor", "bad"],
        &["context", "--cursor", "bad"],
    ] {
        assert_eq!(cli(&dir, flags).status.code(), Some(2));
    }
    for (name, cursor) in [
        ("engram_decisions", json!(null)),
        ("engram_decisions", json!(" ")),
        ("engram_decisions", json!(1)),
        ("engram_decisions", json!("bad")),
        ("engram_context", json!("bad")),
    ] {
        let params = json!({"name":name,"arguments":{"cwd":CWD,"query":TOPIC,"cursor":cursor}});
        let err = handle_rpc_checked(&cfg, &kb, "tools/call", &params).unwrap_err();
        assert_eq!(err.code, -32602);
    }
    assert_eq!(fs::read_to_string(gate).unwrap(), raw);
}
