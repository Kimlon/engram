//! Exercise successive refreshes of a single live Codex history. Keep both
//! writer connections open so committed changes can reside entirely in WAL.
use engram::builder::{run_build, run_lint, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::{Database, SourceRecordRow};
use engram::model::{BuildSummary, SearchHit};
use engram::recall::{run_search, show_session, SearchOptions};
use rusqlite::{params, Connection};
use serde_json::json;
use std::{fs, path::Path};
use tempfile::TempDir;

fn insert(db: &Connection, thread: &str, ordinal: i64, text: &str) {
    let (kind, body) = if ordinal == 1 {
        ("userMessage", json!({"content":text}))
    } else {
        ("agentMessage", json!({"phase":"final_answer","text":text}))
    };
    db.execute(
        "INSERT INTO thread_items VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            thread,
            kind,
            1_795_500_000_000_i64 + ordinal * 1000,
            ordinal,
            body.to_string()
        ],
    )
    .unwrap();
}

fn setup(root: &Path) -> (Connection, Config) {
    let path = root.join("thread_history_1.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         CREATE TABLE thread_items(thread_id TEXT, item_type TEXT, created_at_ms INTEGER,
             rollout_ordinal INTEGER, item_json TEXT, PRIMARY KEY(thread_id, rollout_ordinal));",
    )
    .unwrap();
    insert(&db, "main", 1, "核对任务队列");
    insert(&db, "main", 2, "消息写入 amberqueue 后继续。");
    insert(&db, "other", 1, "核对监控采样");
    insert(&db, "other", 2, "使用 jadeprobe 采样。");
    let cfg = Config {
        kb_root: root.join("kb").to_string_lossy().into_owned(),
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: path.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    (db, cfg)
}

fn build(cfg: &Config) -> BuildSummary {
    let summary = run_build(
        cfg,
        Path::new(&cfg.kb_root),
        &BuildOptions {
            quiet: true,
            ..BuildOptions::default()
        },
    )
    .unwrap();
    assert_eq!(summary.files_failed, 0, "{:?}", summary.warnings);
    summary
}

fn archive(cfg: &Config) -> Database {
    Database::open_readonly(Path::new(&cfg.kb_root)).unwrap()
}

fn record(cfg: &Config, id: &str) -> SourceRecordRow {
    let mut rows = archive(cfg).load_source_records_for_canonical(id).unwrap();
    assert_eq!(rows.len(), 1, "{id}");
    rows.pop().unwrap()
}

fn search(cfg: &Config, query: &str) -> Vec<SearchHit> {
    run_search(
        cfg,
        Path::new(&cfg.kb_root),
        &SearchOptions {
            query: query.into(),
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap()
    .0
}

#[test]
fn build_timings_only_include_stages_that_ran() {
    let dir = TempDir::new().unwrap();
    let (_db, cfg) = setup(dir.path());
    let full = build(&cfg);
    for stage in [
        "inventory",
        "setup",
        "scan",
        "parse",
        "collect",
        "sanitize",
        "resolve",
        "index",
        "views",
        "publish",
    ] {
        assert!(full.timings_ms.contains_key(stage), "{stage}");
    }
    assert!(full.timings_ms.values().sum::<u128>() <= full.elapsed_ms);
    let warm = build(&cfg);
    assert_eq!(warm.files_parsed, 0);
    assert_eq!(warm.timings_ms.len(), 1);
    assert!(warm.timings_ms["inventory"] <= warm.elapsed_ms);
}

#[test]
fn appended_then_rewritten_interior_message_matches_independent_full_build() {
    let dir = TempDir::new().unwrap();
    let (db, cfg) = setup(dir.path());
    assert_eq!(build(&cfg).sessions_total, 2);
    insert(&db, "main", 3, "下游读取 violetbatch。");
    assert_eq!(build(&cfg).sessions_upserted, 1);
    assert_eq!(search(&cfg, "violetbatch")[0].canonical_id, "codex:main");

    // No change to rowid, count, byte length, timestamps, ordinals or tail.
    assert_eq!("amberqueue".len(), "coralqueue".len());
    let changed = db
        .execute(
            "UPDATE thread_items SET item_json=replace(item_json,'amberqueue','coralqueue')
         WHERE thread_id='main' AND rollout_ordinal=2",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    assert_eq!(build(&cfg).sessions_upserted, 1);
    assert!(search(&cfg, "amberqueue").is_empty());
    let fresh = Config {
        kb_root: dir.path().join("fresh").to_string_lossy().into_owned(),
        ..cfg.clone()
    };
    assert_eq!(build(&fresh).sessions_total, 2);
    for id in ["codex:main", "codex:other"] {
        let got = record(&cfg, id);
        let expected = record(&fresh, id);
        assert_eq!(got.prompts, expected.prompts);
        assert_eq!(got.asst, expected.asst);
        assert_eq!(got.timeline, expected.timeline);
        assert_eq!((got.start, got.end), (expected.start, expected.end));
        assert_eq!(
            (got.msgs, got.raw_chars),
            (expected.msgs, expected.raw_chars)
        );
    }
    for query in ["coralqueue", "violetbatch", "jadeprobe"] {
        let hits = search(&cfg, query);
        let expected = search(&fresh, query);
        assert_eq!(hits.len(), 1, "{query}");
        assert_eq!(hits.len(), expected.len());
        assert_eq!(hits[0].canonical_id, expected[0].canonical_id);
        assert_eq!(hits[0].snippet, expected[0].snippet);
        assert_eq!(hits[0].match_location, expected[0].match_location);
        assert!(hits[0].snippet.contains(query));
    }
}

#[test]
fn deletion_then_same_id_reappearance_cannot_reuse_prior_body() {
    let dir = TempDir::new().unwrap();
    let (db, cfg) = setup(dir.path());
    build(&cfg);
    let old = archive(&cfg)
        .get_session_by_id_or_prefix("codex:main")
        .unwrap()
        .unwrap();
    db.execute("DELETE FROM thread_items WHERE thread_id='main'", [])
        .unwrap();
    let removed = build(&cfg);
    assert_eq!((removed.sessions_deleted, removed.sessions_total), (1, 1));
    assert_eq!(
        archive(&cfg).load_all_canonical_ids_in_sources().unwrap(),
        ["codex:other"]
    );
    assert!(!Path::new(&cfg.kb_root).join(old.raw_md_path).exists());
    assert!(search(&cfg, "amberqueue").is_empty());
    assert_eq!(search(&cfg, "jadeprobe")[0].canonical_id, "codex:other");

    insert(&db, "main", 1, "恢复任务队列");
    insert(&db, "main", 2, "恢复之后只写入 silverbuffer。");
    assert_eq!(build(&cfg).sessions_total, 2);
    let restored = record(&cfg, "codex:main");
    assert_eq!(restored.prompts, ["恢复任务队列"]);
    assert_eq!(restored.asst, ["恢复之后只写入 silverbuffer。"]);
    assert_eq!(search(&cfg, "silverbuffer")[0].canonical_id, "codex:main");
    assert!(search(&cfg, "amberqueue").is_empty());
}

#[test]
fn state_wal_restores_edits_made_while_thread_was_excluded() {
    let dir = TempDir::new().unwrap();
    let (db, cfg) = setup(dir.path());
    let state = Connection::open(dir.path().join("state_8.sqlite")).unwrap();
    state
        .execute_batch(
            "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         CREATE TABLE threads(id TEXT PRIMARY KEY, cwd TEXT, source TEXT);
         INSERT INTO threads VALUES ('main','/before','cli'), ('other','/same','cli');",
        )
        .unwrap();
    build(&cfg);
    assert_eq!(search(&cfg, "amberqueue")[0].cwd, "/before");
    state
        .execute("UPDATE threads SET cwd='/after' WHERE id='main'", [])
        .unwrap();
    build(&cfg);
    assert_eq!(search(&cfg, "amberqueue")[0].cwd, "/after");

    state
        .execute(
            r#"UPDATE threads SET source='{"subagent":"worker"}' WHERE id='main'"#,
            [],
        )
        .unwrap();
    assert_eq!(build(&cfg).sessions_total, 1);
    assert!(search(&cfg, "amberqueue").is_empty());
    insert(&db, "main", 3, "恢复时检查 hiddenjournal。");
    assert_eq!(build(&cfg).sessions_total, 1);
    assert!(search(&cfg, "hiddenjournal").is_empty());
    assert_eq!(
        archive(&cfg).load_all_canonical_ids_in_sources().unwrap(),
        ["codex:other"]
    );
    state
        .execute("UPDATE threads SET source='cli' WHERE id='main'", [])
        .unwrap();
    assert_eq!(build(&cfg).sessions_total, 2);
    let restored = record(&cfg, "codex:main");
    assert_eq!(restored.cwd, "/after");
    assert_eq!(restored.asst.len(), 2);
    assert_eq!(search(&cfg, "hiddenjournal")[0].canonical_id, "codex:main");
    assert_eq!(search(&cfg, "jadeprobe")[0].cwd, "/same");
}

#[test]
fn credential_context_crosses_threads_in_both_refresh_directions() {
    let dir = TempDir::new().unwrap();
    let (db, cfg) = setup(dir.path());
    let kb = Path::new(&cfg.kb_root);
    insert(&db, "main", 3, "第一次出现 MossValue73! 的记录。");
    build(&cfg);
    assert_eq!(search(&cfg, "MossValue73")[0].canonical_id, "codex:main");

    // A new context must scrub the untouched thread. Its next edit must
    // still be protected by that context in the now unchanged other thread.
    insert(&db, "other", 3, "配置 password=MossValue73! 完成。");
    for round in 0..2 {
        if round == 1 {
            insert(&db, "main", 4, "再核对一次 MossValue73! 的记录。");
        }
        assert_eq!(build(&cfg).sessions_total, 2);
        assert!(search(&cfg, "MossValue73").is_empty());
        assert_eq!(record(&cfg, "codex:main").asst.len(), 2 + round);
        for id in ["codex:main", "codex:other"] {
            assert!(!record(&cfg, id).asst.join("\n").contains("MossValue73"));
            let session = archive(&cfg)
                .get_session_by_id_or_prefix(id)
                .unwrap()
                .unwrap();
            let raw = fs::read_to_string(kb.join(session.raw_md_path)).unwrap();
            assert!(!raw.contains("MossValue73"));
            let timeline = show_session(kb, id, "timeline", 1200).unwrap().unwrap();
            assert!(!timeline.contains("MossValue73"));
        }
        let lint = run_lint(kb).unwrap();
        assert_eq!(lint.leak_count, 0, "{:?}", lint.issues);
        assert_eq!(lint.io_errors, 0);
    }
}
