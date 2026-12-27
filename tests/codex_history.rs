use engram::adapters::{
    codex_state_available, dependency_signature, iter_sessions_with_outcome, parse_codex_db,
    ParseOutcome,
};
use engram::builder::{has_unindexed_changes, run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::Database;
use engram::model::Turn;
use engram::recall::{run_search, show_session, SearchOptions};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{fs, path::Path};
use tempfile::TempDir;

const BASE_MS: i64 = 1_794_500_000_000;

fn history(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE thread_items(thread_id TEXT, item_type TEXT, created_at_ms INTEGER,
                                   rollout_ordinal INTEGER, item_json TEXT);",
    )
    .unwrap();
    db
}

fn item(db: &Connection, thread: &str, n: i64, kind: &str, message: Value) {
    db.execute(
        "INSERT INTO thread_items VALUES (?1,?2,?3,?4,?5)",
        params![thread, kind, BASE_MS + n * 1000, n, message.to_string()],
    )
    .unwrap();
}

fn state(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         CREATE TABLE threads(id TEXT PRIMARY KEY, cwd TEXT, source TEXT);",
    )
    .unwrap();
    db
}

fn config(paths: &[&Path]) -> Config {
    Config {
        sources_only: true,
        sources: paths
            .iter()
            .map(|path| SourceConfig {
                agent: "codex".to_owned(),
                root: path.to_string_lossy().into_owned(),
            })
            .collect(),
        ..Config::default()
    }
}

#[test]
fn codex_rejects_an_oversized_desktop_catalog() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("thread_history_1.sqlite");
    let _history = history(&path);
    fs::create_dir(dir.path().join("sqlite")).unwrap();
    fs::File::create(dir.path().join("sqlite/codex.db"))
        .unwrap()
        .set_len(2 * 1024 * 1024 * 1024 + 1)
        .unwrap();
    let err = parse_codex_db(&path).unwrap_err();
    assert!(err.to_string().contains("size"), "{err}");
}

#[cfg(unix)]
#[test]
fn codex_rejects_a_linked_desktop_catalog() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("thread_history_1.sqlite");
    let _history = history(&path);
    fs::create_dir(dir.path().join("sqlite")).unwrap();
    std::os::unix::fs::symlink(&path, dir.path().join("sqlite/codex.db")).unwrap();
    assert!(parse_codex_db(&path).is_err());
}

#[test]
fn sqlite_text_and_legacy_content_keep_order_phase_and_redaction() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("thread_history_1.sqlite");
    let kb = dir.path().join("kb");
    let history = history(&path);
    item(
        &history,
        "main",
        5,
        "agentMessage",
        json!({"type":"agentMessage",
        "phase":"final_answer", "text":"最终决定，保留 orbitstamp 中文标记。\npassword=SyntheticKey77!",
        "content":"do not duplicate"}),
    );
    item(
        &history,
        "main",
        1,
        "userMessage",
        json!({"type":"userMessage",
        "content":[{"type":"text","text":"先检查标记 SyntheticKey77!"},{"type":"image","text":"ignored"}]}),
    );
    item(
        &history,
        "main",
        2,
        "agentMessage",
        json!({"phase":"commentary","text":"正在核对。"}),
    );
    item(
        &history,
        "main",
        3,
        "userMessage",
        json!({"content":"还要保留旧版标记。"}),
    );
    item(
        &history,
        "main",
        4,
        "agentMessage",
        json!({"text":"  ", "content":[
        {"type":"system","text":"ignored"},{"type":"reasoning","text":"ignored"},
        {"type":"tool_result","text":"ignored"},{"type":"output_text","text":"收到。"}]}),
    );
    item(
        &history,
        "main",
        6,
        "agentMessage",
        json!({"content":"兼容旧版。"}),
    );
    item(
        &history,
        "main",
        7,
        "agentMessage",
        json!({"phase":"analysis","text":"ignored"}),
    );
    item(
        &history,
        "main",
        8,
        "agentMessage",
        json!({"type":"agentMessage","newPayload":"ignored"}),
    );
    item(&history, "main", 9, "reasoning", json!({"text":"ignored"}));
    item(
        &history,
        "internal",
        0,
        "agentMessage",
        json!({"text":"internal only"}),
    );
    item(
        &history,
        "internal",
        1,
        "userMessage",
        json!({"content":"# AGENTS.md instructions"}),
    );

    assert!(!codex_state_available(&path));
    let sessions = parse_codex_db(&path).unwrap();
    assert_eq!(sessions.len(), 1);
    let row = &sessions[0];
    assert_eq!(row.id, "main");
    assert_eq!(row.msgs, 6);
    assert_eq!(row.unsupported_messages, 1);
    assert_eq!(
        row.prompts,
        ["先检查标记 SyntheticKey77!", "还要保留旧版标记。"]
    );
    assert_eq!(row.asst[0], "正在核对。");
    assert_eq!(row.asst[1], "收到。");
    assert!(row.asst[2].contains("orbitstamp"));
    assert_eq!(row.asst[3], "兼容旧版。");
    let ts = |n| Some((BASE_MS / 1000 + n) as f64);
    assert_eq!(
        row.timeline,
        [
            Turn::prompt(0, ts(1)),
            Turn::assistant(0, ts(2)).with_phase(Some("commentary")),
            Turn::prompt(1, ts(3)),
            Turn::assistant(1, ts(4)),
            Turn::assistant(2, ts(5)).with_phase(Some("final_answer")),
            Turn::assistant(3, ts(6)),
        ]
    );

    let cfg = config(&[&path]);
    let summary = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!((summary.sessions_total, summary.files_failed), (1, 0));
    assert!(summary.warnings.iter().any(|w| w.contains("unsupported")));
    let db = Database::open_readonly(&kb).unwrap();
    let stored = db
        .load_winning_source_record("codex:main")
        .unwrap()
        .unwrap();
    assert_eq!(stored.timeline, row.timeline);
    assert_eq!(stored.unsupported_messages, 1);
    assert!(!stored.asst.join(" ").contains("SyntheticKey77!"));
    assert!(!stored.prompts.join(" ").contains("SyntheticKey77!"));
    let (hits, _, _) = run_search(
        &cfg,
        &kb,
        &SearchOptions {
            query: "orbitstamp".to_owned(),
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert_eq!(hits[0].canonical_id, "codex:main");
    for mode in ["conclusions", "full"] {
        let text = show_session(&kb, "codex:main", mode, 1200)
            .unwrap()
            .unwrap();
        assert!(text.contains("orbitstamp"));
        assert!(!text.contains("SyntheticKey77!"));
    }
}

#[test]
fn versioned_state_fills_only_missing_cwd_and_limits_exclusions_to_history() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let path = root.join("thread_history_3.sqlite");
    let history = history(&path);
    for id in ["a", "b", "c", "child"] {
        item(
            &history,
            id,
            1,
            "userMessage",
            json!({"content":"核对文件。"}),
        );
    }
    let old = state(&root.join("state_9.sqlite"));
    old.execute_batch("INSERT INTO threads VALUES ('b','/old','cli'), ('c','/only-old','cli');")
        .unwrap();
    let new = state(&root.join("state_10.sqlite"));
    new.execute_batch(
        r#"INSERT INTO threads VALUES
        ('a','/unused','cli'), ('b','/new','{"subagent":null}'),
        ('child','/repo','{"subagent":{"other":"test"}}'),
        ('outside','/repo','{"subagent":"worker"}');"#,
    )
    .unwrap();
    fs::create_dir(root.join("sqlite")).unwrap();
    let cat = Connection::open(root.join("sqlite/codex.db")).unwrap();
    cat.execute_batch("CREATE TABLE local_thread_catalog(thread_id TEXT, display_title TEXT, cwd TEXT);
        INSERT INTO local_thread_catalog VALUES ('a','primary title','/primary'), ('b','second','');").unwrap();
    assert!(codex_state_available(&path));
    let ParseOutcome::Mixed(records, excluded) =
        iter_sessions_with_outcome(&path, Some("codex")).unwrap()
    else {
        panic!("expected a mix of normal and excluded threads");
    };
    assert_eq!(excluded, ["codex:child"]);
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].title, "primary title");
    assert_eq!(records[0].cwd, "/primary");
    assert_eq!(records[1].cwd, "/new");
    assert_eq!(records[2].cwd, "/only-old");
}

#[test]
fn state_wal_alone_reclassifies_cached_jsonl_and_state_loss_preserves_history() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let path = root.join("thread_history_1.sqlite");
    let kb = root.join("kb");
    let jsonl = root.join("rollout-child.jsonl");
    let header = json!({"type":"session_meta", "payload":{"id":"child"}});
    let prompt = json!({"type":"response_item","payload":{
        "type":"message","role":"user","content":"childmarker"
    }});
    fs::write(&jsonl, format!("{header}\n{prompt}\n")).unwrap();
    let db = history(&path);
    for id in ["old", "main", "child"] {
        item(
            &db,
            id,
            1,
            "userMessage",
            json!({"content":format!("question {id}")}),
        );
        item(
            &db,
            id,
            2,
            "agentMessage",
            json!({"text":format!("answer {id}")}),
        );
    }
    let state_path = root.join("state_5.sqlite");
    let state = state(&state_path);
    state
        .execute_batch(
            r#"INSERT INTO threads VALUES
        ('old','/repo','{"subagent":"worker"}'),
        ('main','/before','cli'),('child','/repo','cli');"#,
        )
        .unwrap();

    let cfg = config(&[&path, &jsonl]);
    let build = || run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    let get = |id: &str| {
        Database::open_readonly(&kb)
            .unwrap()
            .get_session_by_id_or_prefix(id)
            .unwrap()
    };
    let first = build();
    assert_eq!(first.sessions_total, 2);
    assert!(get("codex:old").is_none());
    assert!(get("codex:child").is_some());
    assert!(!has_unindexed_changes(&cfg, &kb).unwrap());
    let before = dependency_signature(&path, "codex");
    let before_sniff = dependency_signature(&path, "generic");
    state
        .execute_batch(
            r#"UPDATE threads SET source='cli' WHERE id='old';
        UPDATE threads SET cwd='/after' WHERE id='main';
        UPDATE threads SET source='{"subagent":{"other":"worker"}}' WHERE id='child';"#,
        )
        .unwrap();
    assert_ne!(before, dependency_signature(&path, "codex"));
    assert_ne!(before_sniff, dependency_signature(&path, "generic"));
    assert!(has_unindexed_changes(&cfg, &kb).unwrap());
    let changed = build();
    assert_eq!(
        (
            changed.files_parsed,
            changed.files_skipped_cached,
            changed.sessions_total
        ),
        (1, 1, 2)
    );
    assert!(get("codex:old").is_some());
    assert!(get("codex:child").is_none());
    assert_eq!(get("codex:main").unwrap().cwd, "/after");
    assert_eq!(build().files_parsed, 0);
    drop(state);
    fs::rename(&state_path, root.join("state-offline")).unwrap();
    assert!(!codex_state_available(&path));
    let preserved = build();
    assert_eq!(preserved.sessions_total, 2);
    assert!(preserved.files_failed > 0);
    assert!(get("codex:child").is_none());
    assert_eq!(get("codex:main").unwrap().cwd, "/after");
    let force = BuildOptions {
        force: true,
        ..BuildOptions::default()
    };
    assert!(run_build(&cfg, &kb, &force).is_err());
    assert!(get("codex:child").is_none());
    assert_eq!(get("codex:main").unwrap().cwd, "/after");
}

#[test]
fn state_unrecognized_schema_or_corruption_cannot_publish_unfiltered_history() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let path = root.join("thread_history_1.sqlite");
    let db = history(&path);
    item(
        &db,
        "child",
        0,
        "userMessage",
        json!({"content":"only user prompt"}),
    );
    let state_path = root.join("state_8.sqlite");
    let state = state(&state_path);
    state
        .execute_batch(r#"INSERT INTO threads VALUES('child','/repo','{"subagent":"worker"}');"#)
        .unwrap();
    let result = iter_sessions_with_outcome(&path, Some("codex")).unwrap();
    assert!(matches!(result, ParseOutcome::Excluded(ids) if ids == ["codex:child"]));
    state
        .execute_batch("ALTER TABLE threads RENAME COLUMN source TO other;")
        .unwrap();
    assert!(parse_codex_db(&path).is_err());
    drop(state);
    fs::write(&state_path, b"broken database").unwrap();
    assert!(parse_codex_db(&path).is_err());
}

#[test]
fn shared_session_id_never_excludes_parent_thread() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("thread_history_1.sqlite");
    let kb = dir.path().join("kb");
    let db = history(&path);
    for id in ["main", "worker"] {
        item(
            &db,
            id,
            1,
            "userMessage",
            json!({"content":format!("question about {id}")}),
        );
    }
    let child = dir.path().join("rollout-child.jsonl");
    let meta = json!({"type":"session_meta","payload":{"session_id":"main","id":"worker","parent_thread_id":"main","source":{"subagent":{"other":"review"}}}});
    let inherited =
        json!({"type":"session_meta","payload":{"session_id":"main","id":"main","source":"cli"}});
    fs::write(&child, format!("{meta}\n{inherited}\n")).unwrap();
    let cfg = config(&[&path, &child]);
    let build = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(build.sessions_total, 1);
    assert_eq!(
        Database::open_readonly(&kb)
            .unwrap()
            .load_all_canonical_ids_in_sessions()
            .unwrap(),
        ["codex:main"]
    );
}

#[test]
fn updating_one_thread_only_reindexes_that_thread_and_keeps_other_hits() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("thread_history_1.sqlite");
    let kb = dir.path().join("kb");
    let sql = history(&path);
    for id in ["a", "b", "c"] {
        item(
            &sql,
            id,
            1,
            "userMessage",
            json!({"content":format!("Question about test{id}")}),
        );
        item(
            &sql,
            id,
            2,
            "agentMessage",
            json!({"text":format!("Final answer for retained{id}"),"phase":"final_answer"}),
        );
    }
    let cfg = config(&[&path]);
    let build = || run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(build().sessions_upserted, 3);
    item(
        &sql,
        "b",
        3,
        "agentMessage",
        json!({"text":"Update nextentrymarker","phase":"final_answer"}),
    );
    let refresh = build();
    assert_eq!(refresh.files_parsed, 1);
    assert_eq!(refresh.sessions_upserted, 1);
    for (query, expected) in [
        ("retaineda", "a"),
        ("nextentrymarker", "b"),
        ("retainedc", "c"),
    ] {
        let hits = run_search(
            &cfg,
            &kb,
            &SearchOptions {
                query: query.to_owned(),
                ..SearchOptions::default()
            },
        )
        .unwrap()
        .0;
        assert_eq!(hits[0].id, expected);
    }
    assert_eq!(build().files_parsed, 0);

    // The role text is the same but a phase revision changes the timeline and conclusions.
    sql.execute(
        "UPDATE thread_items SET item_json=?1 WHERE thread_id='b' AND rollout_ordinal=3",
        params![json!({"text":"Update nextentrymarker","phase":"commentary"}).to_string()],
    )
    .unwrap();
    assert_eq!(build().sessions_upserted, 1);
    let db = Database::open_readonly(&kb).unwrap();
    let record = db.load_winning_source_record("codex:b").unwrap().unwrap();
    assert_eq!(
        record.timeline.last().unwrap().phase,
        engram::model::Phase::Commentary
    );
}
