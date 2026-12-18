//! Status assertions use a single item's evidence, including when two checks
//! began in the same answer and only one was verified in a later session.
use engram::config::Config;
use engram::mcp::handle_rpc_checked;
use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const CWD: &str = "/work/cedar";
const TOPIC: &str = "CedarLaunch";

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
    for (id, ts, text) in [
        (
            "plan",
            1_796_083_200,
            "CedarLaunch 真机重启尚未验证。CedarLaunch 音频播放尚未验证。",
        ),
        ("check", 1_796_083_300, "CedarLaunch 真机重启验证通过。"),
    ] {
        let meta =
            json!({"type":"session_meta","timestamp":ts,"payload":{"session_id":id,"cwd":CWD}});
        let prompt = json!({"type":"response_item","timestamp":ts+1,
            "payload":{"type":"message","role":"user","content":"请核对 CedarLaunch 的检查结果。"}});
        let answer = json!({"type":"response_item","timestamp":ts+2,
            "payload":{"type":"message","role":"assistant","phase":"final_answer","content":text}});
        fs::write(
            src.join(format!("rollout-{id}.jsonl")),
            format!("{meta}\n{prompt}\n{answer}\n"),
        )
        .unwrap();
    }
    let out = cli(&dir, &["build"]);
    assert!(out.status.success(), "{out:?}");
    dir
}

fn evaluate(dir: &TempDir, mut cases: Value) -> Output {
    for case in cases.as_array_mut().unwrap() {
        case["query"] = json!(TOPIC);
        case["cwd"] = json!(CWD);
    }
    let suite = json!({"version":1,"cases":cases});
    fs::write(dir.path().join("suite.json"), suite.to_string()).unwrap();
    let out = cli(
        dir,
        &[
            "eval",
            "suite.json",
            "--decisions",
            "--rounds",
            "1",
            "--strict",
            "--json",
        ],
    );
    for bytes in [&out.stdout, &out.stderr] {
        let text = String::from_utf8_lossy(bytes);
        for private in [
            TOPIC,
            CWD,
            "codex:",
            "真机重启",
            "音频播放",
            "expected_status",
        ] {
            assert!(
                !text.contains(private),
                "private status suite data in output"
            );
        }
    }
    out
}

#[test]
fn required_evidence_and_order_are_item_local_but_forbidden_is_global() {
    let dir = archive();
    let restart = json!({"session_id":"codex:plan","kind":"pending","text":"真机重启尚未验证"});
    let audio = json!({"session_id":"codex:plan","kind":"pending","text":"音频播放尚未验证"});
    let passed =
        json!({"session_id":"codex:check","kind":"verification","text":"真机重启验证通过"});
    let out = evaluate(
        &dir,
        json!([
            {"id":"s1","expected_status":"verified","required":[restart,passed],"ordered":true,"deep":true},
            {"id":"s2","expected_status":"pending","required":[audio]},
            {"id":"s3","expected_status":"verified","required":[audio,passed]},
            {"id":"s4","expected_status":"pending","required":[restart]},
            {"id":"s5","expected_status":"verified","required":[passed,restart],"ordered":true},
            {"id":"s6","expected_status":"verified","required":[passed],"forbidden":[audio]}
        ]),
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    let rows = &data["cases"];
    assert_eq!(rows[0]["outcome"], "ok", "{data}");
    assert_eq!(rows[1]["outcome"], "ok");
    assert_eq!(rows[2]["outcome"], "status_mismatch");
    assert_eq!(rows[3]["outcome"], "status_mismatch");
    assert_eq!(rows[4]["outcome"], "unconfirmed_order");
    assert_eq!(rows[5]["outcome"], "forbidden");
    let summary = &data["summary"];
    assert_eq!(summary["passed"], 2);
    assert_eq!(summary["verified"], summary["references"]);
    assert_eq!(summary["mcp_decisions_ms"]["samples"], 6);
}

#[test]
fn status_requires_evidence_and_rejects_invalid_parameters() {
    let dir = archive();
    for cases in [
        json!([{"id":"a","expected_status":"pending","no_answer":true}]),
        json!([{"id":"b","expected_status":"done","required":[
            {"session_id":"codex:plan","kind":"pending","text":"真机重启尚未验证"}
        ]}]),
    ] {
        let out = evaluate(&dir, cases);
        assert!(!out.status.success() && out.stdout.is_empty());
    }
    assert!(!cli(&dir, &["context", "--status"]).status.success());
    let cfg = Config::load(Some(&dir.path().join("config.json"))).unwrap();
    for (name, status) in [
        ("engram_context", json!(false)),
        ("engram_decisions", json!("true")),
    ] {
        let bad = json!({"name":name,"arguments":{"query":TOPIC,"cwd":CWD,"status":status}});
        let err = handle_rpc_checked(&cfg, &dir.path().join("kb"), "tools/call", &bad).unwrap_err();
        assert_eq!(err.code, -32602);
    }
}
