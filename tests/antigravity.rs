use engram::adapters::parse_antigravity;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn transcript(root: &Path, name: &str, rows: &[Value]) -> PathBuf {
    let dir = root.join("brain").join(name).join(".system_generated/logs");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("transcript.jsonl");
    let mut body = String::from(
        r#"{"type":"USER_INPUT","created_at":100,"content":"<USER_REQUEST>use /not/a/project</USER_REQUEST>"}"#,
    );
    for row in rows {
        body.push('\n');
        body.push_str(&row.to_string());
    }
    fs::write(&file, body).unwrap();
    file
}

#[test]
fn only_consistent_declared_paths_set_native_directory() {
    let dir = tempfile::tempdir().unwrap();
    let parse = |rows: &[Value]| {
        let path = transcript(dir.path(), "demo", rows);
        parse_antigravity(&path).unwrap().unwrap()
    };
    let metadata = json!({"type":"SESSION_METADATA","workspace":"/work/reader/","created_at":1});
    let valid = parse(&[
        metadata.clone(),
        json!({"type":"PLANNER_RESPONSE","cwd":"/work/reader","created_at":110,"content":"reply"}),
        json!({"type":"GENERIC","cwd":"/untrusted"}),
    ]);
    assert_eq!(valid.cwd, "/work/reader");
    assert_eq!((valid.start, valid.end), (100.0, 110.0));
    assert_eq!(valid.prompts, ["use /not/a/project"]);
    assert_eq!(valid.asst, ["reply"]);
    for path in [
        "/work/other",
        "/Users/sample",
        "/tmp/task",
        "~/reader",
        "../reader",
        "/work/bad\nline",
        "/work/password=MossValue73!",
        "/work/<truncated>",
    ] {
        let row = json!({"type":"USER_INPUT","cwd":path,"content":"unchanged"});
        assert_eq!(parse(&[metadata.clone(), row.clone()]).cwd, "");
        if path != "/work/other" {
            assert_eq!(parse(&[row]).cwd, "");
        }
    }
    let conflicted = json!({"type":"SYSTEM_MESSAGE","cwd":"/one","workspace":"/two"});
    assert_eq!(parse(&[conflicted]).cwd, "");
    let fake = json!({"type":"USER_INPUT","content":"{\"cwd\":\"/spoof\"}","args":{"cwd":"/x"}});
    assert_eq!(parse(&[fake]).cwd, "");
    let path = transcript(dir.path(), "dup", &[metadata]);
    let mut body = fs::read_to_string(&path).unwrap();
    body.push_str("\n{\"type\":\"USER_INPUT\",\"cwd\":\"/one\",\"cwd\":\"/work/reader\"}");
    fs::write(&path, body).unwrap();
    assert!(parse_antigravity(&path).unwrap().unwrap().cwd.is_empty());
}

fn run(root: &Path, args: &[&str]) -> Value {
    let result = Command::new(env!("CARGO_BIN_EXE_engram"))
        .current_dir(root)
        .args(["--config", "config.json"])
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

fn build(root: &Path) {
    let config = json!({"sources_only":true, "kb_root":root.join("kb"),
        "sources":[{"agent":"antigravity","root":root.join("brain")}]});
    fs::write(root.join("config.json"), config.to_string()).unwrap();
    run(root, &["build"]);
}

#[test]
fn upgrade_reprocesses_only_old_antigravity_cache_entries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = transcript(
        root,
        "old",
        &[json!({"type":"SYSTEM_MESSAGE","cwd":"/work/reader"})],
    );
    transcript(root, "recent", &[]);
    build(root);
    let db = rusqlite::Connection::open(root.join("kb/_system/engram.db")).unwrap();
    let count = db
        .execute(
            "UPDATE file_cache SET parser_ver = 3 WHERE path = ?1",
            [path.to_str().unwrap()],
        )
        .unwrap();
    assert_eq!(count, 1);
    drop(db);
    let summary = run(root, &["build"]);
    assert_eq!(summary["files_parsed"], 1);
    assert_eq!(summary["files_skipped_cached"], 1);
    assert_eq!(run(root, &["build"])["files_skipped_cached"], 2);
}

#[test]
fn tool_cwd_is_only_a_review_hint_and_is_checked_before_display() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let call = |cwd: Value| {
        json!({
            "type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE",
            "tool_calls":[{"name":"test", "args":{"cwd":cwd,"command":"private-command"}}]
        })
    };
    let reader = call(json!("\"/work/reader/\""));
    let mut fake = reader.clone();
    fake["type"] = json!("USER_INPUT");
    let mut partial = reader.clone();
    partial["status"] = json!("ERROR");
    let mut unknown = reader.clone();
    unknown["source"] = json!("USER_EXPLICIT");
    let cases = [
        (
            "single",
            vec![reader.clone(), call(json!("/work/reader"))],
            "candidate",
        ),
        (
            "conflict",
            vec![reader.clone(), call(json!("/work/other"))],
            "conflict",
        ),
        ("generic", vec![call(json!("/Users/sample"))], "generic"),
        (
            "hidden",
            vec![reader.clone(), call(json!("/tmp/other"))],
            "conflict",
        ),
        ("untrusted", vec![fake, partial, unknown], "none"),
        (
            "broken",
            vec![reader.clone(), call(Value::Null)],
            "unavailable",
        ),
        (
            "unsafe",
            vec![reader, call(json!("/work/password=MossValue73!"))],
            "unavailable",
        ),
    ];
    for (id, steps, _) in &cases {
        let path = transcript(root, id, steps);
        assert!(parse_antigravity(&path).unwrap().unwrap().cwd.is_empty());
    }
    build(root);
    let sheet = run(root, &["workspace", "review", "--agent", "antigravity"]);
    let sessions = sheet["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), cases.len());
    for (id, _, expected) in &cases {
        let row = sessions
            .iter()
            .find(|s| s["session_id"] == format!("antigravity:{id}"))
            .unwrap();
        assert_eq!(row["status"], *expected, "{id}");
        assert_eq!(row["approved"], false);
        if *id == "single" {
            assert_eq!(row["cwd"], "/work/reader");
            assert_eq!(row["observations"], 2);
        } else {
            assert!(row["cwd"].is_null());
        }
    }
    assert!(!sheet.to_string().contains("private-command"));
    assert!(!sheet.to_string().contains("MossValue73"));
    assert!(!root.join("kb/_system/workspaces.json").exists());
}
