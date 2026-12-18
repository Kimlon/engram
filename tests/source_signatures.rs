use engram::adapters::{dependency_signature, discover};
use engram::builder::{
    has_changes_in_sources, has_unindexed_changes, run_build, BuildOptions, KbReadLock,
};
use engram::config::{Config, SourceConfig};
use engram::db::Database;
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;

fn config(path: &Path) -> Config {
    Config {
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: path.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    }
}

fn build(cfg: &Config, kb: &Path) {
    let summary = run_build(
        cfg,
        kb,
        &BuildOptions {
            quiet: true,
            ..BuildOptions::default()
        },
    )
    .unwrap();
    assert_eq!(summary.files_failed, 0, "{:?}", summary.warnings);
    assert!(!has_unindexed_changes(cfg, kb).unwrap());
    let cache = Database::open_readonly(kb)
        .unwrap()
        .load_file_cache()
        .unwrap();
    assert!(!cache.is_empty());
    for (path, meta) in cache {
        assert_eq!(
            meta.dep_sig,
            dependency_signature(Path::new(&path), &meta.agent)
        );
    }
}

fn rollout(path: &Path, id: &str, value: &str, seconds: u64) {
    let meta = json!({"type":"session_meta","timestamp":1765000000,"payload":{"session_id":id,"cwd":"/demo"}});
    let turn = json!({"type":"response_item","timestamp":1765000001,"payload":{"type":"message","role":"user","content":format!("Check the {value} queue.")}});
    let mut f = fs::File::create(path).unwrap();
    writeln!(f, "{meta}\n{turn}").unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

#[test]
fn siblings_keep_the_original_signature_and_detect_changes_after_discovery() {
    let dir = TempDir::new().unwrap();
    let kb = dir.path().join("kb");
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    let cfg = config(&src.join("../sessions"));
    let a = src.join("rollout-a.jsonl");
    let b = src.join("rollout-b.jsonl");
    rollout(&a, "a", "amber", 100);
    rollout(&b, "b", "amber", 100);
    build(&cfg, &kb);
    let previously_discovered = discover(&cfg.sources, false);
    let changed = || {
        let _lock = KbReadLock::acquire(&kb).unwrap();
        has_changes_in_sources(&cfg, &kb, &previously_discovered).unwrap()
    };

    let size = fs::metadata(&b).unwrap().len();
    rollout(&b, "b", "azure", 110);
    assert_eq!(fs::metadata(&b).unwrap().len(), size);
    assert!(changed());
    build(&cfg, &kb);
    assert!(!changed());
    let mut file = fs::OpenOptions::new().append(true).open(&b).unwrap();
    writeln!(file, "{}", json!({"type":"event_msg","timestamp":1765000002,"payload":{"type":"user_message","message":"Check retries."}})).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(110))
        .unwrap();
    assert!(changed());
    build(&cfg, &kb);

    let c = src.join("rollout-c.jsonl");
    rollout(&c, "c", "coral", 120);
    assert!(has_unindexed_changes(&cfg, &kb).unwrap());
    fs::remove_file(&c).unwrap();
    assert!(!has_unindexed_changes(&cfg, &kb).unwrap());
    fs::remove_file(&b).unwrap();
    assert!(has_unindexed_changes(&cfg, &kb).unwrap());
}

#[cfg(unix)]
#[test]
fn linked_directories_and_replaced_siblings_resolve_the_current_target() {
    use std::os::unix::fs::symlink;
    let dir = TempDir::new().unwrap();
    let kb = dir.path().join("kb");
    let link = dir.path().join("current");
    let cfg = config(&link);
    let first = dir.path().join("first");
    let next = dir.path().join("next");
    for path in [&first, &next] {
        fs::create_dir(path).unwrap();
        rollout(&path.join("rollout-a.jsonl"), "a", "amber", 100);
        rollout(&path.join("rollout-b.jsonl"), "b", "azure", 100);
    }
    symlink(&first, &link).unwrap();
    build(&cfg, &kb);
    fs::remove_file(&link).unwrap();
    symlink(&next, &link).unwrap();
    assert!(has_unindexed_changes(&cfg, &kb).unwrap());
    build(&cfg, &kb);

    // A cached list can outlive a file being replaced by a symlink. Both
    // targets have the same size and mtime, so only the real path differs.
    let list = discover(&cfg.sources, false);
    let b = next.join("rollout-b.jsonl");
    fs::remove_file(&b).unwrap();
    symlink(first.join("rollout-b.jsonl"), &b).unwrap();
    let _lock = KbReadLock::acquire(&kb).unwrap();
    assert!(has_changes_in_sources(&cfg, &kb, &list).unwrap());
}

#[test]
fn committed_wal_writes_are_visible_while_the_main_database_is_unchanged() {
    let dir = TempDir::new().unwrap();
    let kb = dir.path().join("kb");
    let history = dir.path().join("thread_history_1.sqlite");
    let db = Connection::open(&history).unwrap();
    db.execute_batch(
        r#"PRAGMA journal_mode=WAL;
           PRAGMA wal_autocheckpoint=0;
           CREATE TABLE thread_items(thread_id TEXT, item_type TEXT, created_at_ms INTEGER,
                rollout_ordinal INTEGER, item_json TEXT);
           INSERT INTO thread_items VALUES ('a','userMessage',1765000000000,1,'{"content":"Check the amber queue."}');"#,
    )
    .unwrap();
    let cfg = config(&history);
    build(&cfg, &kb);
    let before = fs::read(&history).unwrap();
    db.execute_batch(
        r#"INSERT INTO thread_items VALUES ('a','agentMessage',1765000001000,2,'{"text":"Queue cleared."}');"#,
    ).unwrap();
    assert_eq!(fs::read(&history).unwrap(), before);
    assert!(has_unindexed_changes(&cfg, &kb).unwrap());
}
