//! Local evaluation must never publish the questions, answers or target sessions.
use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

const PROJECT: &str = "/work/saffron";

fn session(root: &Path, id: &str, cwd: &str, answer: &str) {
    let meta = json!({"type":"session_meta","timestamp":1765000000,
        "payload":{"session_id":id,"cwd":cwd}});
    let user = json!({"type":"response_item","timestamp":1765000001,
        "payload":{"type":"message","role":"user","content":"Which route did we choose?"}});
    let reply = json!({"type":"response_item","timestamp":1765000002,
        "payload":{"type":"message","role":"assistant","phase":"final_answer","content":answer}});
    fs::write(
        root.join(format!("codex/rollout-{id}.jsonl")),
        format!("{meta}\n{user}\n{reply}\n"),
    )
    .unwrap();
}

fn archive(min_sessions: usize) -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("codex")).unwrap();
    session(
        root,
        "alpha",
        PROJECT,
        "orchidroute uses a violet bridge at rivergate.",
    );
    session(root, "beta", PROJECT, "rivergate has a copper ferry.");
    session(
        root,
        "gamma",
        "/work/saffron-next",
        "quartzbeacon is offshore.",
    );
    let kb = root.join("kb");
    let cfg: Config = serde_json::from_value(json!({
        "kb_root":kb, "sources_only":true,
        "sources":[{"agent":"codex","root":root.join("codex")}],
        "gate":{"min_sessions":min_sessions,"min_compression":0,"min_payoff":0}
    }))
    .unwrap();
    cfg.save(Some(&root.join("config.json"))).unwrap();
    let build = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(build.sessions_total, 3, "{:?}", build.warnings);
    assert_eq!(
        build.gate.status,
        if min_sessions <= 3 {
            "active"
        } else {
            "dormant"
        }
    );
    dir
}

fn eval(dir: &TempDir, cases: &Value, args: &[&str]) -> Output {
    let root = dir.path();
    let suite = json!({"version":1,"cases":cases});
    fs::write(root.join("cases.json"), suite.to_string()).unwrap();
    Command::new(env!("CARGO_BIN_EXE_engram"))
        .current_dir(root)
        .env("HOME", root)
        .arg("--config")
        .arg(root.join("config.json"))
        .args(["eval", "cases.json"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn measures_search_once_per_case_and_round_without_echoing_private_material() {
    let dir = archive(1);
    let cases = json!([
        {"id":"p1","query":"orchidroute","cwd":PROJECT,"agent":"codex",
         "expected":["codex:beta", "codex:alpha"],"evidence":"violet bridge"},
        {"id":"n1","query":"quartzbeacon","cwd":PROJECT,"no_answer":true}
    ]);
    let output = eval(&dir, &cases, &["--json", "--rounds", "2", "--strict"]);
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["version"], 1);
    assert_eq!(report["rounds"], 2);
    let summary = &report["summary"];
    for key in ["positives", "negatives", "hit_at_1", "hit_at_5"] {
        assert_eq!(summary[key], 1, "{key}");
    }
    assert_eq!(summary["mrr_at_5"].as_f64(), Some(1.0));
    assert_eq!(summary["passed"], 2);
    assert_eq!(summary["false_positives"], 0);
    let ms = &summary["mcp_search_ms"];
    assert_eq!(ms["samples"], 4);
    assert!(ms["p95"].as_f64().unwrap() >= ms["p50"].as_f64().unwrap());
    let rows = &report["cases"];
    assert_eq!(rows[0]["id"], "p1");
    assert_eq!(rows[0]["rank"], 1);
    assert_eq!(rows[1]["id"], "n1");
    assert_eq!(rows[1]["rank"], Value::Null);
    for key in ["snippet", "timeline", "context"] {
        assert_eq!(rows[0][key], true, "{key}");
        assert_eq!(rows[1][key], Value::Null, "{key}");
    }
    let human = eval(&dir, &cases, &[]);
    assert!(human.status.success(), "{human:?}");
    for bytes in [output.stdout, output.stderr, human.stdout, human.stderr] {
        let text = String::from_utf8(bytes).unwrap();
        for private in [
            PROJECT,
            "orchidroute",
            "quartzbeacon",
            "codex:",
            "violet bridge",
        ] {
            assert!(!text.contains(private), "{text}");
        }
    }
}

#[test]
fn diagnoses_misses_and_keeps_evidence_scoped_to_the_expected_session() {
    let dir = archive(1);
    let cases = json!([
        {"id":"a","query":"orchidroute","expected":["codex:alph"]},
        {"id":"b","query":"quartzbeacon","cwd":PROJECT,"expected":["codex:gamma"]},
        {"id":"c","query":"orchidroute","no_answer":true},
        {"id":"d","query":"rivergate","cwd":PROJECT,"expected":["codex:beta"],"evidence":"violet bridge"},
        {"id":"e","query":"qqzxnonexistent","expected":["codex:alpha"]}
    ]);
    let normal = eval(&dir, &cases, &["--json"]);
    assert!(normal.status.success(), "{normal:?}");
    let strict = eval(&dir, &cases, &["--json", "--strict"]);
    assert_eq!(strict.status.code(), Some(1));
    for out in [normal, strict] {
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["rounds"], 1);
        let summary = &report["summary"];
        assert_eq!(summary["passed"], 0);
        assert_eq!(summary["false_positives"], 1);
        assert_eq!(summary["hit_at_5"], 1);
        let rows = &report["cases"];
        assert_eq!(rows[0]["outcome"], "missing_target");
        assert_eq!(rows[1]["outcome"], "out_of_scope");
        assert_eq!(rows[2]["outcome"], "false_positive");
        assert_eq!(rows[3]["outcome"], "evidence_miss");
        for key in ["snippet", "timeline", "context"] {
            assert_eq!(rows[3][key], false, "{key}");
        }
        assert_eq!(rows[4]["outcome"], "not_top5");
    }
}

#[test]
fn rejects_ambiguous_or_incomplete_cases_and_out_of_range_rounds() {
    let dir = archive(1);
    let valid = json!({"id":"a","query":"orchidroute","no_answer":true});
    for cases in [
        json!([valid, valid]),
        json!([{"id":"a","query":"  ","no_answer":true}]),
        json!([{"id":"a","query":"x","no_answer":true,"unexpected":true}]),
        json!([{"id":"a","query":"x"}]),
        json!([{"id":"a","query":"x","expected":["codex:alpha"],"no_answer":true}]),
    ] {
        assert!(!eval(&dir, &cases, &["--json"]).status.success(), "{cases}");
    }
    for rounds in ["0", "21"] {
        assert!(!eval(&dir, &json!([valid]), &["--rounds", rounds])
            .status
            .success());
    }
}

#[test]
fn dormant_evaluation_cannot_auto_refresh_even_with_enough_new_sources() {
    let dir = archive(4);
    session(dir.path(), "delta", PROJECT, "quartzbeacon is visible.");
    let gate = dir.path().join("kb/_system/gate.json");
    let before = fs::read(&gate).unwrap();
    let cases = json!([{"id":"p1","query":"orchidroute","expected":["codex:alpha"]}]);
    assert!(!eval(&dir, &cases, &["--json"]).status.success());
    assert_eq!(fs::read(gate).unwrap(), before);
}
