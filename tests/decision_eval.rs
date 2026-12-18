//! Decision evaluation exercises the CLI against a real, isolated archive.
use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const CWD: &str = "/work/cedar";
const TOPIC: &str = "CedarLaunch";

fn command(dir: &TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_engram"));
    cmd.current_dir(dir.path())
        .env("HOME", dir.path())
        .arg("--config")
        .arg(dir.path().join("config.json"));
    cmd
}

fn archive() -> TempDir {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    let cfg = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
        "sources":[{"agent":"codex","root":src}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
    fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();
    for (id, cwd, turns) in [
        (
            "plan",
            CWD,
            &[
                ("user", "CedarLaunch 是否改为默认开启？"),
                ("assistant", "最终决定，CedarLaunch 默认开启。"),
                ("user", "改一下，CedarLaunch 默认关闭。"),
                ("assistant", "CedarLaunch 启动测试通过。"),
                (
                    "user",
                    "再核对 CedarLaunch 的真机重启，password=DemoValue88!",
                ),
                ("assistant", "CedarLaunch 真机重启尚未验证。"),
            ][..],
        ),
        (
            "outside",
            "/work/cedar-next",
            &[
                ("user", "改一下，CedarLaunch 改为 outside_only。"),
                ("assistant", "CedarLaunch 真机重启验证通过。"),
                ("user", "我决定采用 SableFence。"),
            ][..],
        ),
    ] {
        let start = 1_796_083_200_u64;
        let meta =
            json!({"type":"session_meta","timestamp":start,"payload":{"session_id":id,"cwd":cwd}});
        let mut lines = format!("{meta}\n");
        for (i, &(role, text)) in turns.iter().enumerate() {
            let mut payload = json!({"type":"message","role":role,"content":text});
            if role == "assistant" {
                payload["phase"] = json!("final_answer");
            }
            let msg =
                json!({"type":"response_item","timestamp":start+i as u64+1,"payload":payload});
            lines.push_str(&format!("{msg}\n"));
        }
        fs::write(src.join(format!("rollout-{id}.jsonl")), lines).unwrap();
    }
    let build = command(&dir).arg("build").output().unwrap();
    assert!(build.status.success(), "{build:?}");
    dir
}

fn eval(dir: &TempDir, cases: &Value, flags: &[&str]) -> Output {
    let suite = json!({"version":1,"cases":cases});
    fs::write(dir.path().join("suite.json"), suite.to_string()).unwrap();
    let out = command(dir)
        .args(["eval", "suite.json", "--decisions"])
        .args(flags)
        .output()
        .unwrap();
    for bytes in [&out.stdout, &out.stderr] {
        let text = String::from_utf8_lossy(bytes).to_lowercase();
        for private in [
            CWD,
            TOPIC,
            "SableFence",
            "codex:",
            "默认开启",
            "默认关闭",
            "真机重启",
            "DemoValue88",
        ] {
            assert!(
                !text.contains(&private.to_lowercase()),
                "private material in evaluation output"
            );
        }
    }
    out
}

fn timeline() -> Value {
    json!({"id":"p1","query":TOPIC,"cwd":CWD,"agent":"codex","ordered":true,
        "since":"2026-01-01","limit":3,"max_tokens":1200,
        "required":[
            {"session_id":"codex:plan","kind":"request","role":"prompt","index":0,"text":"是否改为默认开启"},
            {"session_id":"codex:plan","kind":"decision","role":"assistant","index":0,"text":"默认开启"},
            {"session_id":"codex:plan","kind":"user_update","role":"prompt","index":1,"text":"默认关闭"},
            {"session_id":"codex:plan","kind":"verification","role":"assistant","index":1,"text":"启动测试通过"},
            {"session_id":"codex:plan","kind":"pending","role":"assistant","index":2,"text":"真机重启尚未验证"}
        ],
        "forbidden":[{"session_id":"codex:outside"},{"kind":"verification","text":"真机重启"}]})
}

#[test]
fn verifies_ordered_evidence_without_disclosing_the_private_suite() {
    let dir = archive();
    let cases = json!([timeline(), {"id":"n1","query":"SableFence","cwd":CWD,"no_answer":true}]);
    let out = eval(&dir, &cases, &["--json", "--strict"]);
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let summary = &report["summary"];
    assert_eq!(summary["passed"], 2);
    assert_eq!(summary["required"], 5);
    assert_eq!(summary["matched"], 5);
    assert_eq!(summary["forbidden_hits"], 0);
    assert!(summary["references"].as_u64().unwrap() >= 5);
    assert_eq!(summary["verified"], summary["references"]);
    for (i, id) in ["p1", "n1"].iter().enumerate() {
        assert_eq!(report["cases"][i]["id"], *id);
        assert_eq!(report["cases"][i]["outcome"], "ok");
    }
    assert!(eval(&dir, &cases, &[]).status.success());
}

#[test]
fn rejects_reversal_wrong_origin_wrong_case_forbidden_event_and_false_abstention() {
    let dir = archive();
    let mut reversed = timeline();
    reversed["required"].as_array_mut().unwrap().swap(1, 2);
    let cases = json!([
        reversed,
        {"id":"p2","query":TOPIC,"cwd":CWD,"required":[
            {"session_id":"codex:plan","kind":"decision","text":"默认开启","role":"assistant","index":2}]},
        {"id":"p3","query":TOPIC,"cwd":CWD,"required":[
            {"session_id":"codex:plan","kind":"decision","text":"cedarlaunch"}]},
        {"id":"p4","query":TOPIC,"cwd":CWD,"required":[
            {"session_id":"codex:plan","kind":"user_update","text":"默认关闭"}],
            "forbidden":[{"kind":"pending","role":"assistant","index":2}]},
        {"id":"n1","query":TOPIC,"cwd":CWD,"no_answer":true}
    ]);
    for strict in [false, true] {
        let flags: &[&str] = if strict {
            &["--json", "--strict"]
        } else {
            &["--json"]
        };
        let out = eval(&dir, &cases, flags);
        assert_eq!(out.status.code(), Some(i32::from(strict)), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["summary"]["passed"], 0);
        assert_eq!(report["summary"]["forbidden_hits"], 1);
        let rows = report["cases"].as_array().unwrap();
        assert_eq!(rows.len(), 5);
        assert!(rows
            .iter()
            .all(|row| row["outcome"].as_str().unwrap() != "ok"));
    }
}

#[test]
fn missing_evidence_breaks_down_without_disclosing_the_target() {
    let dir = archive();
    let out = eval(
        &dir,
        &json!([{"id":"explain", "query":TOPIC, "cwd":CWD, "required":[
            {"session_id":"codex:outside","kind":"decision","text":"默认开启"},
            {"session_id":"codex:plan","kind":"verification","text":"真机重启尚未验证"},
            {"session_id":"codex:plan","kind":"decision","text":"missing excerpt"}
        ]}]),
        &["--json"],
    );
    assert!(out.status.success(), "{out:?}");
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    for key in ["not_selected", "wrong_kind", "not_shown"] {
        assert_eq!(data["summary"][key], 1);
        assert_eq!(data["cases"][0][key], 1);
    }
}

#[test]
fn missing_event_time_invalidates_order_but_not_the_evidence() {
    let dir = archive();
    let db = rusqlite::Connection::open(dir.path().join("kb/_system/engram.db")).unwrap();
    db.execute(
        "UPDATE source_records SET timeline_json=json_set(timeline_json, '$[1].ts', null)
        WHERE canonical_id='codex:plan'",
        [],
    )
    .unwrap();
    drop(db);
    let mut ordered = timeline();
    ordered.as_object_mut().unwrap().remove("since");
    let mut unordered = ordered.clone();
    unordered["id"] = json!("p2");
    unordered["ordered"] = json!(false);
    let out = eval(&dir, &json!([ordered, unordered]), &["--json"]);
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(report["cases"][0]["outcome"], "ok");
    assert_eq!(report["cases"][1]["outcome"], "ok");
}

#[test]
fn malformed_expectations_cannot_silently_pass() {
    let dir = archive();
    for cases in [
        json!([timeline(), timeline()]),
        json!([{"id":"a","query":TOPIC,"cwd":CWD,"required":[{"kind":"decision","text":"默认开启"}]}]),
        json!([{"id":"a","query":TOPIC,"cwd":CWD,"required":[{"session_id":"codex:plan","kind":"decision","text":"  "}]}]),
        json!([{"id":"a","query":TOPIC,"cwd":CWD,"no_answer":true,"required":timeline()["required"]}]),
        json!([{"id":"a","query":TOPIC,"cwd":CWD,"required":timeline()["required"],"forbidden":[{}]}]),
    ] {
        assert!(!eval(&dir, &cases, &["--json"]).status.success(), "{cases}");
    }
}

#[test]
fn a_tiny_budget_cannot_establish_the_absence_of_evidence() {
    let dir = archive();
    let mut partial = timeline();
    partial["max_tokens"] = json!(1);
    let cases =
        json!([partial,{"id":"n1","query":TOPIC,"cwd":CWD,"max_tokens":1,"no_answer":true}]);
    let out = eval(&dir, &cases, &["--json", "--strict"]);
    assert_eq!(out.status.code(), Some(1));
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    for row in data["cases"].as_array().unwrap() {
        assert_eq!(row["truncated"], true);
        assert_eq!(row["outcome"], "incomplete");
    }
}

#[test]
fn dormant_evaluation_does_not_auto_wake_or_rewrite_the_gate() {
    let dir = archive();
    let gate = dir.path().join("kb/_system/gate.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&gate).unwrap()).unwrap();
    state["status"] = json!("dormant");
    let raw = state.to_string();
    fs::write(&gate, &raw).unwrap();
    fs::write(dir.path().join("sessions/rollout-new.jsonl"), "{}\n").unwrap();
    let out = eval(&dir, &json!([timeline()]), &["--json"]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(fs::read_to_string(gate).unwrap(), raw);
}
