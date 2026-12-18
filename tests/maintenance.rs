use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::{Database, SCHEMA_VERSION};
use engram::maintenance::{backup, check, restore};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(Result::unwrap)
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            (
                e.path().strip_prefix(root).unwrap().to_owned(),
                fs::read(e.path()).unwrap(),
            )
        })
        .collect()
}

fn empty_kb() -> (TempDir, PathBuf) {
    let sandbox = TempDir::new().unwrap();
    let kb = sandbox.path().join("kb");
    Database::open(&kb).unwrap();
    fs::write(kb.join("_system/build.lock"), "pid=0").unwrap();
    (sandbox, kb)
}

#[test]
fn backup_restores_committed_wal_personal_files_and_empty_dirs() {
    let (sandbox, kb) = empty_kb();
    let snapshot = sandbox.path().join("snapshot");
    let restored = sandbox.path().join("restored");
    let sidecar = "_system/个人标记.json";
    fs::write(kb.join(sidecar), "custom data").unwrap();
    fs::create_dir(kb.join("wiki")).unwrap();
    let conn = Connection::open(kb.join("_system/engram.db")).unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL; INSERT INTO meta VALUES ('wal_only', 'yes');")
        .unwrap();
    assert!(
        fs::metadata(kb.join("_system/engram.db-wal"))
            .unwrap()
            .len()
            > 0
    );
    let before = files(&kb);
    let backup_info = backup(&kb, &snapshot).unwrap();
    assert_eq!(before, files(&kb));
    drop(conn);
    assert_eq!(backup_info.schema, SCHEMA_VERSION);
    assert_eq!(backup_info.quick_check, "ok");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&snapshot).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    fs::remove_file(kb.join(sidecar)).unwrap();
    let backup_files = files(&snapshot);
    let restored_info = restore(&snapshot, &restored).unwrap();
    assert_eq!(backup_files, files(&snapshot));
    assert_eq!(backup_info.files, restored_info.files);
    assert_eq!(backup_info.bytes, restored_info.bytes);
    assert_eq!(
        fs::read_to_string(restored.join(sidecar)).unwrap(),
        "custom data"
    );
    assert!(restored.join("wiki").is_dir());
    let db = Database::open_readonly(&restored).unwrap();
    assert_eq!(db.get_meta("wal_only").unwrap().as_deref(), Some("yes"));
    assert!(!kb.join(sidecar).exists());
}

#[test]
fn refuses_overwrite_nesting_tampered_missing_and_extra_files() {
    let (sandbox, kb) = empty_kb();
    let snapshot = sandbox.path().join("snapshot");
    let target = sandbox.path().join("target");
    fs::create_dir(&target).unwrap();
    assert!(backup(&kb, &target).is_err());
    assert!(backup(&kb, &kb.join("nested")).is_err());
    backup(&kb, &snapshot).unwrap();
    assert!(restore(&snapshot, &kb).is_err());
    assert!(restore(&snapshot, &snapshot.join("nested")).is_err());
    assert!(restore(&snapshot, &target).is_err());
    fs::remove_dir(&target).unwrap();
    let extra = snapshot.join("archive/extra");
    fs::write(&extra, "extra").unwrap();
    assert!(restore(&snapshot, &target).is_err());
    assert!(!target.exists());
    fs::remove_file(extra).unwrap();
    let lock = snapshot.join("archive/_system/build.lock");
    fs::write(&lock, "pid=1").unwrap();
    assert!(restore(&snapshot, &target).is_err());
    fs::remove_file(lock).unwrap();
    assert!(restore(&snapshot, &target).is_err());
    assert!(!target.exists());
}

#[cfg(unix)]
#[test]
fn refuses_symlinked_archive_entries_and_destinations() {
    use std::os::unix::fs::symlink;
    let (sandbox, kb) = empty_kb();
    let snapshot = sandbox.path().join("snapshot");
    let alias = sandbox.path().join("alias");
    symlink(&kb, &alias).unwrap();
    assert!(backup(&alias, &snapshot).is_err());
    assert!(backup(&kb, &alias.join("nested")).is_err());
    let entry = kb.join("symlink");
    symlink(&alias, &entry).unwrap();
    assert!(backup(&kb, &snapshot).is_err());
    assert!(!snapshot.exists());
    fs::remove_file(entry).unwrap();
    backup(&kb, &snapshot).unwrap();
    let target = sandbox.path().join("restore");
    symlink(&kb, snapshot.join("archive/symlink")).unwrap();
    assert!(restore(&snapshot, &target).is_err());
    assert!(!target.exists());
}

#[test]
fn rejects_interrupted_invalid_and_newer_databases_without_writes() {
    let (sandbox, kb) = empty_kb();
    let snapshot = sandbox.path().join("snapshot");
    let marker = kb.join("_system/build.intent");
    fs::write(&marker, "interrupted").unwrap();
    assert!(backup(&kb, &snapshot).is_err());
    fs::remove_file(marker).unwrap();
    Database::open(&kb)
        .unwrap()
        .set_meta("build_in_progress", "1")
        .unwrap();
    let before = files(&kb);
    assert!(backup(&kb, &snapshot).is_err());
    assert!(check(
        &Config {
            sources_only: true,
            ..Default::default()
        },
        &kb
    )
    .is_err());
    assert_eq!(before, files(&kb));
    let db = Database::open(&kb).unwrap();
    db.set_meta("build_in_progress", "0").unwrap();
    db.set_meta("schema_version", "9999").unwrap();
    drop(db);
    assert!(backup(&kb, &snapshot).is_err());
    fs::write(kb.join("_system/engram.db"), "bad bytes").unwrap();
    assert!(backup(&kb, &snapshot).is_err());
    assert!(!snapshot.exists());
}

#[test]
fn upgrade_check_rehearses_migration_in_isolation_and_counts_new_sessions() {
    let sandbox = TempDir::new().unwrap();
    let kb = sandbox.path().join("kb");
    let source = sandbox.path().join("src");
    fs::create_dir(&source).unwrap();
    let cfg = Config {
        kb_root: kb.to_string_lossy().into_owned(),
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: source.to_string_lossy().into_owned(),
        }],
        ..Default::default()
    };
    let record = r#"{"type":"session_meta","timestamp":1765000000,"payload":{"id":"before"}}
{"type":"event_msg","timestamp":1765000001,"payload":{"type":"user_message","message":"private question"}}
"#;
    fs::write(source.join("rollout-before.jsonl"), record).unwrap();
    run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    let stable = check(&cfg, &kb).unwrap();
    assert!(stable.ready);
    assert!(!stable.migration_required);
    assert_eq!(stable.added + stable.removed, 0);
    Database::open(&kb)
        .unwrap()
        .set_meta("schema_version", "4")
        .unwrap();
    fs::write(
        source.join("rollout-after.jsonl"),
        record.replace("before", "after"),
    )
    .unwrap();
    let before = files(&kb);
    let config = sandbox.path().join("config.json");
    cfg.save(Some(&config)).unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_engram"))
        .arg("--config")
        .arg(config)
        .arg("upgrade-check")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{:?}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(!String::from_utf8_lossy(&run.stdout).contains("private question"));
    let json: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(json["schema_before"], "4");
    assert_eq!(json["schema_target"], SCHEMA_VERSION);
    assert_eq!(json["migration_required"], true);
    assert_eq!(json["sessions_before"], 1);
    assert_eq!(json["sessions_after"], 2);
    assert_eq!(json["added"], 1);
    assert_eq!(json["removed"], 0);
    assert_eq!(json["ready"], true);
    assert_eq!(before, files(&kb));
}
