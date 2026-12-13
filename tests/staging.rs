use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::Database;
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn prepare_rebuild() -> (TempDir, Config, PathBuf) {
    let sandbox = TempDir::new().unwrap();
    let kb = sandbox.path().join("kb");
    let source = sandbox.path().join("rollout-stage.jsonl");
    let cfg = Config {
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: source.to_string_lossy().into_owned(),
        }],
        sources_only: true,
        ..Config::default()
    };
    let v1 = r#"{"type":"session_meta","timestamp":1765000000,"payload":{"id":"stage"}}
{"type":"event_msg","timestamp":1765000001,"payload":{"type":"user_message","message":"Original session title"}}
"#;
    fs::write(&source, v1).unwrap();
    let first = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(first.sessions_total, 1);
    fs::write(source, v1.replace("Original", "Updated")).unwrap();
    (sandbox, cfg, kb)
}

fn assert_preserved(cfg: &Config, kb: &Path, force: bool) {
    let system = kb.join("_system");
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(system.join("manifest.json")).unwrap()).unwrap();
    let mut paths = vec![
        system.join("engram.db"),
        system.join("gate.json"),
        system.join("manifest.json"),
        system.join("graph.json"),
        system.join("last_build.json"),
    ];
    for key in ["raw_files", "wiki_files"] {
        let files = manifest[key].as_array().unwrap();
        assert!(!files.is_empty());
        paths.extend(files.iter().map(|p| kb.join(p.as_str().unwrap())));
    }
    let before: Vec<_> = paths.iter().map(|p| fs::read(p).unwrap()).collect();
    let opts = BuildOptions {
        force,
        ..BuildOptions::default()
    };
    run_build(cfg, kb, &opts).unwrap_err();
    for (path, expected) in paths.iter().zip(before) {
        assert!(
            fs::read(path).unwrap() == expected,
            "changed {}",
            path.display()
        );
    }
    assert!(!system.join("staging").exists());
    assert!(!system.join("build.intent").exists());
    assert!(!system.join("engram.db.bak").is_file());
}

#[test]
fn blocked_index_preserves_live_generation_on_force_and_migration() {
    for force in [true, false] {
        let (_sandbox, cfg, kb) = prepare_rebuild();
        if !force {
            Connection::open(kb.join("_system/engram.db"))
                .unwrap()
                .execute(
                    "UPDATE meta SET value = 'old' WHERE key = 'schema_version'",
                    [],
                )
                .unwrap();
        }
        let index = kb.join("index.md");
        let saved = kb.join("saved-index.md");
        fs::rename(&index, &saved).unwrap();
        fs::create_dir(&index).unwrap();
        assert_preserved(&cfg, &kb, force);
        fs::remove_dir(&index).unwrap();
        fs::rename(saved, index).unwrap();
        let opts = BuildOptions {
            force,
            ..BuildOptions::default()
        };
        run_build(&cfg, &kb, &opts).unwrap();
        let session = Database::open_readonly(&kb)
            .unwrap()
            .get_session_by_id_or_prefix("codex:stage")
            .unwrap()
            .unwrap();
        assert!(session.title.contains("Updated"));
        assert!(fs::read_to_string(kb.join(session.raw_md_path))
            .unwrap()
            .contains("Updated"));
    }
}

#[test]
fn failed_legacy_scrub_never_publishes_plaintext_backup() {
    let (_sandbox, cfg, kb) = prepare_rebuild();
    Connection::open(kb.join("_system/engram.db"))
        .unwrap()
        .execute_batch(
            "UPDATE meta SET value = 'old' WHERE key = 'schema_version';
             DROP TABLE file_secret_cache;
             CREATE TABLE file_secret_cache(secrets_json TEXT);
             INSERT INTO file_secret_cache VALUES ('[\"SyntheticMarker\"]');
             CREATE TRIGGER fail_scrub BEFORE DELETE ON file_secret_cache
             BEGIN SELECT RAISE(ABORT, 'blocked scrub'); END;",
        )
        .unwrap();
    assert_preserved(&cfg, &kb, false);
}

#[test]
fn backup_must_succeed_and_include_committed_wal_pages() {
    let (_sandbox, cfg, kb) = prepare_rebuild();
    let backup = kb.join("_system/engram.db.bak");
    fs::create_dir(&backup).unwrap();
    assert_preserved(&cfg, &kb, true);
    fs::remove_dir(&backup).unwrap();
    {
        let live = Connection::open(kb.join("_system/engram.db")).unwrap();
        live.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        live.execute_batch("PRAGMA journal_mode=WAL; INSERT INTO meta (key, value) VALUES ('wal_only', 'committed');").unwrap();
    }
    assert!(
        fs::metadata(kb.join("_system/engram.db-wal"))
            .unwrap()
            .len()
            > 0
    );
    run_build(
        &cfg,
        &kb,
        &BuildOptions {
            force: true,
            ..BuildOptions::default()
        },
    )
    .unwrap();
    let snapshot = Database::open_readonly_at_path(&backup).unwrap();
    assert_eq!(
        snapshot.get_meta("wal_only").unwrap().as_deref(),
        Some("committed")
    );
}

#[cfg(unix)]
#[test]
fn symlinked_snapshot_parent_aborts_promotion() {
    let (sandbox, cfg, kb) = prepare_rebuild();
    let month = fs::read_dir(kb.join("raw"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let moved = sandbox.path().join("moved");
    fs::rename(&month, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &month).unwrap();
    assert_preserved(&cfg, &kb, true);
}
