use engram::adapters::{discover, iter_sessions_checked};
use engram::builder::{has_unindexed_changes, run_build, run_lint, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::Database;
use engram::recall::{run_search, SearchOptions};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn header(id: &str, version: u8) -> Value {
    json!({"type":"session","version":version,"id":id,"cwd":"/original",
        "createdAt":1780000000123_i64,"isSeeded":false,"delegationDepth":0})
}

fn prompt(text: &str) -> Value {
    json!({"type":"user/message","seq":0,"time":1780000000456_i64,
        "data":{"role":"user","source":{"kind":"user"},"content":[{"type":"text","text":text}]}})
}

fn answer(text: &str) -> Value {
    json!({"type":"assistant/message","seq":1,"time":1780000001234_i64,
        "data":{"message":{"role":"assistant","content":[
            {"type":"reasoning","text":"hidden reasoning"},{"type":"tool-call","text":"private arguments"},
            {"type":"text","text":text}]},"stream":[{"type":"text-chunks","texts":[text]}]}})
}

fn frame(lines: &str) -> Vec<u8> {
    zstd::stream::encode_all(lines.as_bytes(), 3).unwrap()
}

fn config(root: &Path) -> Config {
    Config {
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "dsh".into(),
            root: root.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    }
}

#[test]
fn discovers_current_generation_and_only_archives_human_and_assistant_text() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("sessions");
    let dir = root.join("--project--/session-id");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("session.v3.jsonl"), "obsolete").unwrap();
    fs::write(dir.join("session.lock"), "unrelated").unwrap();
    fs::write(dir.join("debug.jsonl"), "unrelated").unwrap();
    let path = dir.join("session.v4.jsonl.zstd");
    let mut bytes = frame(&format!(
        "{}\n{}\n",
        header("abc", 4),
        prompt("请检查中文日志")
    ));
    let mut notice = prompt("private instructions");
    notice["data"]["source"]["kind"] = json!("runtime-context");
    let events = [
        answer("只有这条回复"),
        notice,
        json!({"type":"session/title","data":{"title":"old"}}),
        json!({"type":"tool/result","data":{"content":"private output"}}),
        json!({"type":"assistant/attempt","data":{"message":{"content":[{"type":"text","text":"discarded"}]}}}),
        json!({"type":"workspace-root/change","data":{"cwd":"/新项目"}}),
        json!({"type":"session/title","data":{"title":"中文标题"}}),
    ];
    bytes.extend(frame(
        &events.iter().map(|e| format!("{e}\n")).collect::<String>(),
    ));
    fs::write(&path, &bytes).unwrap();
    let src = discover(&config(&root).sources, false);
    assert_eq!(src[0].files, std::slice::from_ref(&path));
    let sessions = iter_sessions_checked(&path, None).unwrap();
    let s = &sessions[0];
    assert_eq!(s.agent, "dsh");
    assert_eq!(s.id, "abc");
    assert_eq!(s.title, "中文标题");
    assert_eq!(s.cwd, "/新项目");
    assert_eq!(s.prompts, ["请检查中文日志"]);
    assert_eq!(s.asst, ["只有这条回复"]);
    assert_eq!(s.msgs, 2);
    assert_eq!(s.start, 1780000000.123);
    assert_eq!(s.end, 1780000001.234);

    let cfg_path = tmp.path().join("config.json");
    fs::write(&cfg_path, "{}").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_engram"))
        .env("DSH_HOME", tmp.path())
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .arg("--config")
        .arg(cfg_path)
        .args(["probe", "--json"])
        .output()
        .unwrap();
    assert!(result.status.success());
    let probe: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(probe["sources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["agent"] == "dsh" && s["sessions"] == 1));
    fs::write(&path, &bytes[..bytes.len() - 2]).unwrap();
    assert!(iter_sessions_checked(&path, Some("dsh")).is_err());
}

#[test]
fn skips_subagents_and_empty_logs_and_rejects_corruption() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("session.v4.jsonl");
    let mut h = header("child", 4);
    fs::write(&path, format!("{h}\n")).unwrap();
    assert!(iter_sessions_checked(&path, None).unwrap().is_empty());
    for (k, v) in [("origin", json!("subagent")), ("delegationDepth", json!(2))] {
        h = header("child", 4);
        h[k] = v;
        fs::write(&path, format!("{h}\n{}\n", prompt("exclude"))).unwrap();
        assert!(iter_sessions_checked(&path, None).unwrap().is_empty());
    }
    for bad in [
        format!("{}\n{}\n{{", header("bad", 4), prompt("incomplete")),
        format!("{}\n", header("bad", 5)),
        format!("{}\n", prompt("no header")),
    ] {
        fs::write(&path, bad).unwrap();
        assert!(iter_sessions_checked(&path, Some("dsh")).is_err());
    }
}

#[test]
fn migration_and_incremental_refresh_preserve_redaction_and_previous_good_archive() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("logs");
    let kb = tmp.path().join("kb");
    fs::create_dir(&dir).unwrap();
    let cfg = config(&dir);
    let build = || run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    let message = prompt("数据库 password=\"DshSecret77!\"");
    let plain = dir.join("session.v3.jsonl");
    fs::write(&plain, format!("{}\n{message}\n", header("migrate", 3))).unwrap();
    assert_eq!(build().sessions_total, 1);
    assert_eq!(build().files_skipped_cached, 1);
    assert!(!has_unindexed_changes(&cfg, &kb).unwrap());

    let path = dir.join("session.v4.jsonl.zstd");
    // A file in the same directory is not by itself proof of a migration.
    fs::write(
        &path,
        frame(&format!("{}\n{message}\n", header("other", 4))),
    )
    .unwrap();
    assert!(run_build(&cfg, &kb, &BuildOptions::default()).is_err());
    assert!(Database::open_readonly(&kb)
        .unwrap()
        .get_session_by_id_or_prefix("dsh:migrate")
        .unwrap()
        .is_some());
    fs::write(
        &path,
        frame(&format!("{}\n{message}\n", header("migrate", 4))),
    )
    .unwrap();
    assert!(has_unindexed_changes(&cfg, &kb).unwrap());
    let migration = build();
    assert_eq!(migration.files_parsed, 1, "{:?}", migration.warnings);
    assert_eq!(migration.sessions_total, 1);
    assert!(!has_unindexed_changes(&cfg, &kb).unwrap());
    let append = |bytes: &[u8]| {
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(bytes)
            .unwrap()
    };
    append(&frame(&format!(
        "{}\n",
        answer("DshSecret77! 修复完成 DshSearchMarker")
    )));
    assert!(has_unindexed_changes(&cfg, &kb).unwrap());
    assert_eq!(build().files_parsed, 1);
    let query = || {
        run_search(
            &cfg,
            &kb,
            &SearchOptions {
                query: "DshSearchMarker".into(),
                agent: Some("dsh".into()),
                force_gate: true,
                ..Default::default()
            },
        )
        .unwrap()
        .0
    };
    let hits = query();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].canonical_id, "dsh:migrate");
    let db = Database::open_readonly(&kb).unwrap();
    let records = db.load_all_source_records().unwrap();
    assert_eq!(records.len(), 1);
    assert!(!records[0].prompts[0].contains("DshSecret77!"));
    assert!(!records[0].asst[0].contains("DshSecret77!"));
    drop(db);
    assert_eq!(run_lint(&kb).unwrap().leak_count, 0);
    append(b"broken frame");
    assert_eq!(build().files_failed, 1);
    assert_eq!(query().len(), 1);
    assert!(has_unindexed_changes(&cfg, &kb).unwrap());
}
