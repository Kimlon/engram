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

#[test]
fn large_inventory_rechecks_every_file_and_preserves_source_order() {
    let dir = TempDir::new().unwrap();
    let kb = dir.path().join("kb");
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    let mut cfg = config(&src);
    // Two roots name the same files. Their original precedence must survive batching.
    cfg.sources.push(SourceConfig {
        agent: "claude".into(),
        root: src.to_string_lossy().into_owned(),
    });
    for i in 0..517 {
        let id = format!("session-{i:04}");
        rollout(&src.join(format!("rollout-{id}.jsonl")), &id, "amber", 100);
    }
    build(&cfg, &kb);
    let db = Database::open_readonly(&kb).unwrap();
    let cached = db.load_file_cache().unwrap();
    assert_eq!(cached.len(), 517);
    assert!(cached.values().all(|f| f.agent == "codex"));
    drop(db);
    let list = discover(&cfg.sources, false);
    let _lock = KbReadLock::acquire(&kb).unwrap();
    assert!(!has_changes_in_sources(&cfg, &kb, &list).unwrap());
    let last = src.join("rollout-session-0516.jsonl");
    rollout(&last, "session-0516", "azure", 110);
    assert!(has_changes_in_sources(&cfg, &kb, &list).unwrap());
    drop(_lock);
    build(&cfg, &kb);
}

#[test]
fn discovery_keeps_component_order_across_nested_batches() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    // A dash sorts before a slash in a native path, but the shorter parent
    // sorts first in component order. Fill two batches and one trailing item.
    let mut expected = Vec::new();
    for name in ["logs-z", "logs", "logs/y"] {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    for i in (0..1025).rev() {
        let name = ["logs-z", "logs", "logs/y"][i % 3];
        let path = root.join(name).join(format!("rollout-{i:04}.jsonl"));
        fs::write(&path, []).unwrap();
        expected.push(path);
    }
    fs::write(root.join("logs/rollout-unsupported.jsonl.gz"), []).unwrap();
    expected.sort();
    let report = config(root).discover_sources();
    assert_eq!(report.sources.len(), 1);
    assert_eq!(report.sources[0].files, expected);
    assert_eq!(report.unsupported_logs.total, 1);
}

#[test]
fn freshness_checks_keep_a_quiet_archive_read_only_and_see_live_wal_commits() {
    let dir = TempDir::new().unwrap();
    let kb = dir.path().join("kb");
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    rollout(&src.join("rollout-test.jsonl"), "test", "amber", 100);
    let cfg = config(&src);
    let built = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(built.files_failed, 0);
    let path = kb.join("_system/engram.db");
    let quiet = || {
        for ext in ["db-wal", "db-shm", "db-journal"] {
            assert!(!path.with_extension(ext).exists(), "unexpected {ext}");
        }
    };
    quiet();
    assert!(!has_unindexed_changes(&cfg, &kb).unwrap());
    quiet();

    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    let before = fs::read(&path).unwrap();
    for (flag, expected) in [("1", true), ("0", false)] {
        writer
            .execute(
                "INSERT OR REPLACE INTO meta(key,value) VALUES ('build_in_progress',?1)",
                [flag],
            )
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(has_unindexed_changes(&cfg, &kb).unwrap(), expected);
    }
}

#[test]
fn report_search_checks_the_current_sources_on_every_call() -> anyhow::Result<()> {
    use engram::recall::{search_page_with_snapshot, search_preview, SearchOptions};

    let dir = TempDir::new()?;
    let kb = dir.path().join("kb");
    let src = dir.path().join("sessions");
    fs::create_dir(&src)?;
    let cfg = config(&src);
    let file = src.join("rollout-main.jsonl");
    rollout(&file, "main", "amber", 100);
    build(&cfg, &kb);
    // Exercise the concurrent path without creating thousands of sources.
    let db = Database::open(&kb)?;
    db.conn
        .execute_batch("CREATE TABLE size_fixture AS SELECT zeroblob(2097152) AS pad")?;
    db.checkpoint_and_close()?;
    assert!(fs::metadata(kb.join("_system/engram.db"))?.len() > 2 * 1024 * 1024);

    let lock = KbReadLock::acquire(&kb)?;
    let options = SearchOptions {
        query: "amber".to_owned(),
        ..Default::default()
    };
    let check = |dirty| -> anyhow::Result<()> {
        let (page, snapshot) = search_page_with_snapshot(&cfg, &kb, &options, &lock);
        let hits = page?.hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "main");
        let snapshot = snapshot?;
        assert!(snapshot.checked_at.is_some());
        assert_eq!(snapshot.has_unindexed_changes, dirty);
        let preview = search_preview(&cfg, &kb, &options, 1200)?;
        assert_eq!(preview.contains("检测到未索引变化"), dirty);
        Ok(())
    };
    check(false)?;
    let extra = src.join("rollout-new.jsonl");
    rollout(&extra, "new", "green", 200);
    check(true)?;
    fs::remove_file(&extra)?;
    check(false)?;
    rollout(&file, "main", "azure", 101);
    check(true)?;
    Ok(())
}

#[test]
fn permuted_and_overlapping_lists_preserve_the_first_owner() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let kb = dir.path().join("kb");
    let src = dir.path().join("sessions");
    fs::create_dir(&src)?;
    let cfg = config(&src);
    for id in ["a", "b", "c"] {
        rollout(&src.join(format!("rollout-{id}.jsonl")), id, "amber", 100);
    }
    build(&cfg, &kb);
    let ordered = discover(&cfg.sources, false);
    let mut permuted = ordered.clone();
    permuted[0].files.swap(1, 2);
    let mut other = ordered[0].clone();
    other.agent = "claude".to_owned();
    let mut overlapped = permuted.clone();
    overlapped.push(other);
    let _lock = KbReadLock::acquire(&kb)?;
    let dirty = |list: &[_]| has_changes_in_sources(&cfg, &kb, list);
    assert!(!dirty(&ordered)?);
    assert!(!dirty(&permuted)?);
    assert!(!dirty(&overlapped)?);
    overlapped.reverse();
    assert!(dirty(&overlapped)?);
    overlapped.reverse();
    rollout(&src.join("rollout-c.jsonl"), "c", "azure", 101);
    assert!(dirty(&ordered)?);
    assert!(dirty(&permuted)?);
    assert!(dirty(&overlapped)?);
    Ok(())
}

#[test]
fn metadata_batches_keep_size_diagnostics_and_late_subdirectories() -> anyhow::Result<()> {
    let dir = TempDir::new()?;
    let root = dir.path();
    fs::create_dir_all(root.join("day"))?;
    let mut expected = Vec::new();
    for i in 0..1550 {
        let p = root.join(format!("rollout-{i:04}.jsonl"));
        fs::write(&p, [])?;
        expected.push(p);
    }
    let extra = root.join("day/rollout-inner.jsonl");
    fs::write(&extra, [])?;
    expected.push(extra);
    let huge = root.join("rollout-over.jsonl");
    fs::File::create(&huge)?.set_len(256 * 1024 * 1024 + 1)?;
    fs::write(root.join("rollout-over.jsonl.zst"), [])?;
    fs::write(root.join("rollout-special.jsonl.xz"), [])?;
    let discovery = config(root).discover_sources();
    expected.sort();
    assert_eq!(discovery.sources.len(), 1);
    assert_eq!(discovery.sources[0].files, expected);
    assert_eq!(discovery.unsupported_logs.total, 1);
    assert_eq!(discovery.skipped_files.len(), 1);
    assert_eq!(discovery.skipped_files[0].path, huge);
    assert_eq!(discovery.skipped_files[0].size_bytes, 256 * 1024 * 1024 + 1);
    assert_eq!(discovery.skipped_files[0].limit_bytes, 256 * 1024 * 1024);
    Ok(())
}

#[cfg(unix)]
#[test]
fn lossy_discovery_paths_keep_first_owner_semantics() -> anyhow::Result<()> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let dir = TempDir::new()?;
    let kb = dir.path().join("kb");
    let src = dir.path().join("sessions");
    fs::create_dir(&src)?;
    let cfg = config(&src);
    let valid = src.join("rollout-�.jsonl");
    rollout(&valid, "ok", "amber", 100);
    build(&cfg, &kb);
    let invalid = src.join(OsString::from_vec(b"rollout-\xff.jsonl".to_vec()));
    assert_eq!(valid.to_string_lossy(), invalid.to_string_lossy());
    assert_ne!(valid, invalid);

    let mut sources = discover(&cfg.sources, false);
    let _lock = KbReadLock::acquire(&kb)?;
    sources[0].files.push(invalid);
    assert!(!has_changes_in_sources(&cfg, &kb, &sources)?);
    sources[0].files.reverse();
    assert!(has_changes_in_sources(&cfg, &kb, &sources)?);
    Ok(())
}

#[test]
fn deferred_size_checks_match_full_discovery_on_growth_caps_and_overlapping_roots(
) -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let src = tmp.path().join("sessions");
    let nested = src.join("month");
    fs::create_dir_all(&nested)?;
    let active = nested.join("rollout-active.jsonl");
    let other = src.join("rollout-quiet.jsonl");
    let extra = nested.join("rollout-extra.jsonl");
    let sibling = extra.with_extension("jsonl.zst");
    for overlapping in [false, true] {
        let mut cfg = config(&src);
        if overlapping {
            cfg.sources.push(config(&nested).sources.pop().unwrap());
        }
        let kb = tmp
            .path()
            .join(if overlapping { "shared" } else { "simple" });
        rollout(&active, "active", "amber", 100);
        rollout(&other, "quiet", "gold", 101);
        build(&cfg, &kb);
        let path = kb.join("_system/engram.db");
        // Exercise the large-reader path without thousands of unrelated files.
        Connection::open(&path)?.execute_batch(
            "CREATE TABLE test_padding(data BLOB);
             INSERT INTO test_padding VALUES(zeroblob(2097152));",
        )?;
        assert!(path.metadata()?.len() >= 2 * 1024 * 1024);
        let compare = |expected| -> anyhow::Result<()> {
            let fast = has_unindexed_changes(&cfg, &kb)?;
            let _lock = KbReadLock::acquire(&kb)?;
            let actual = cfg.discover_sources();
            let full = has_changes_in_sources(&cfg, &kb, &actual.sources)?;
            assert_eq!((fast, full), (expected, expected));
            Ok(())
        };
        compare(false)?;
        fs::File::create(&extra)?.set_len(256 * 1024 * 1024 + 1)?;
        fs::write(&sibling, [])?;
        compare(false)?;
        fs::remove_file(&extra)?;
        compare(true)?;
        fs::remove_file(&sibling)?;
        compare(false)?;
        rollout(&active, "active", "azure", 102);
        compare(true)?;
        rollout(&active, "active", "amber", 100);
        compare(false)?;
        // A plain file over its cap is retained as unavailable. A disappeared
        // file in a readable root is a confirmed removal.
        fs::File::create(&active)?.set_len(256 * 1024 * 1024 + 1)?;
        compare(false)?;
        fs::remove_file(&active)?;
        compare(true)?;
    }
    Ok(())
}
