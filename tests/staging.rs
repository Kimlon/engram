use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::Database;
use rusqlite::Connection;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

#[test]
fn repeated_paths_and_existing_checkpoints_require_replacement() -> anyhow::Result<()> {
    use engram::db::DirtyFileUpdate;
    use engram::model::JsonlCursor;
    use engram::tokenizer::Tokenizer;
    let root = TempDir::new()?;
    let mut db = Database::open(root.path())?;
    let tokenizer = Tokenizer::new(&[], &[]);
    let mut updates: Vec<_> = (0..32)
        .map(|i| DirtyFileUpdate {
            path: format!("file{i}"),
            agent: "codex".into(),
            dep_sig: "sig".into(),
            parser_ver: 1,
            excluded_ids: Vec::new(),
            rows: Vec::new(),
            cursor: Some(JsonlCursor {
                offset: 123,
                prefix_sha256: "test".into(),
            }),
        })
        .collect();
    let count = |db: &Database| {
        db.conn
            .query_row("SELECT count(*) FROM jsonl_cursors", [], |r| {
                r.get::<_, u32>(0)
            })
    };
    let mut replacement = updates[0].clone();
    replacement.cursor = None;
    updates.push(replacement);
    db.commit_incremental_atomically(&[], &updates, &[], &[], &tokenizer)?;
    assert_eq!(count(&db)?, 31);
    updates.pop();
    db.commit_incremental_atomically(&[], &updates, &[], &[], &tokenizer)?;
    assert_eq!(count(&db)?, 32);
    for u in &mut updates {
        u.cursor = None;
    }
    db.commit_incremental_atomically(&[], &updates, &[], &[], &tokenizer)?;
    assert_eq!(count(&db)?, 0);
    Ok(())
}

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

#[cfg(unix)]
#[test]
fn writer_rejects_shared_lock_and_database_before_in_place_changes() -> anyhow::Result<()> {
    for name in [
        "build.lock",
        "engram.db",
        "engram.db-wal",
        "engram.db-shm",
        "engram.db-journal",
    ] {
        let (sandbox, cfg, kb) = prepare_rebuild();
        let managed = kb.join("_system").join(name);
        let outside = sandbox.path().join("outside");
        if name != "engram.db" {
            fs::write(&managed, b"preserve this file")?;
        }
        fs::hard_link(&managed, &outside)?;
        let before = fs::read(&outside)?;
        let result = run_build(&cfg, &kb, &BuildOptions::default());
        assert!(fs::read(&outside)? == before, "modified hard-linked {name}");
        assert!(result.is_err(), "accepted hard-linked {name}");
        assert!(!kb.join("_system/build.intent").exists());
        if name.starts_with("engram.db-") {
            fs::remove_file(managed)?;
        }
        fs::remove_file(outside)?;
        assert_eq!(
            run_build(&cfg, &kb, &BuildOptions::default())?.sessions_total,
            1
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn redirected_lock_must_not_create_a_file_outside_the_archive() -> anyhow::Result<()> {
    use std::os::unix::fs::symlink;
    let (sandbox, cfg, kb) = prepare_rebuild();
    let lock = kb.join("_system/build.lock");
    fs::remove_file(&lock)?;
    let outside = sandbox.path().join("outside");
    symlink(&outside, &lock)?;
    assert!(run_build(&cfg, &kb, &BuildOptions::default()).is_err());
    let _reader = engram::builder::KbReadLock::acquire(&kb);
    assert!(!outside.exists());
    assert!(lock.is_symlink());
    Ok(())
}

#[cfg(unix)]
#[test]
fn incremental_wiki_rejects_redirected_pages_and_cleanup() -> anyhow::Result<()> {
    use std::os::unix::fs::symlink;
    for directory in [true, false] {
        let (sandbox, cfg, kb) = prepare_rebuild();
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(kb.join("_system/manifest.json"))?)?;
        let page = kb.join(manifest["wiki_files"][0].as_str().unwrap());
        let link = if directory {
            kb.join("wiki")
        } else {
            page.clone()
        };
        let moved = sandbox.path().join("unmanaged");
        fs::rename(&link, &moved)?;
        symlink(&moved, &link)?;
        let stale = moved.join(".draft.engram-tmp.1234");
        if directory {
            fs::write(&stale, "unmanaged")?;
        }
        assert_preserved(&cfg, &kb, false);
        assert!(link.is_symlink());
        if directory {
            assert_eq!(fs::read_to_string(stale)?, "unmanaged");
        }
        fs::remove_file(&link)?;
        fs::rename(moved, link)?;
        run_build(&cfg, &kb, &BuildOptions::default())?;
        assert!(fs::read_to_string(page)?.contains("Updated session title"));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn force_keeps_only_byte_identical_published_snapshots() -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let (_sandbox, cfg, kb) = prepare_rebuild();
    let force = BuildOptions {
        force: true,
        ..BuildOptions::default()
    };
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(kb.join("_system/manifest.json"))?)?;
    let raw = kb.join(manifest["raw_files"][0].as_str().unwrap());
    let original = fs::File::open(&raw)?;
    run_build(&cfg, &kb, &force)?;
    let expected = fs::read(&raw)?;
    assert!(std::str::from_utf8(&expected)?.contains("Updated session title"));
    let updated = fs::File::open(&raw)?;
    assert_ne!(updated.metadata()?.ino(), original.metadata()?.ino());

    run_build(&cfg, &kb, &force)?;
    assert_eq!(fs::metadata(&raw)?.ino(), updated.metadata()?.ino());
    assert_eq!(fs::read(&raw)?, expected);
    let mut corrupt = expected.clone();
    corrupt[0] ^= 1;
    fs::write(&raw, corrupt)?;
    run_build(&cfg, &kb, &force)?;
    assert_eq!(fs::read(&raw)?, expected);
    assert_ne!(fs::metadata(&raw)?.ino(), updated.metadata()?.ino());
    fs::remove_file(&raw)?;
    run_build(&cfg, &kb, &force)?;
    assert_eq!(fs::read(&raw)?, expected);
    assert!(!kb.join("_system/build.intent").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn force_detaches_snapshots_shared_with_older_generations() -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let (sandbox, cfg, kb) = prepare_rebuild();
    let force = BuildOptions {
        force: true,
        ..BuildOptions::default()
    };
    run_build(&cfg, &kb, &force)?;
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(kb.join("_system/manifest.json"))?)?;
    let raw = kb.join(manifest["raw_files"][0].as_str().unwrap());
    let expected = fs::read(&raw)?;
    let older = sandbox.path().join("previous-generation.md");
    fs::hard_link(&raw, &older)?;
    assert_eq!(fs::metadata(&raw)?.nlink(), 2);
    run_build(&cfg, &kb, &force)?;
    assert_eq!(fs::read(&older)?, expected);
    fs::write(&older, b"old generation edited independently")?;
    assert_eq!(fs::read(&raw)?, expected);
    assert_eq!(fs::metadata(&raw)?.nlink(), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn ordinary_refresh_rejects_links_in_snapshot_paths_and_recovers() -> anyhow::Result<()> {
    for location in ["root", "month", "snapshot", "temporary"] {
        let (sandbox, cfg, kb) = prepare_rebuild();
        let system = kb.join("_system");
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(system.join("manifest.json"))?)?;
        let raw = kb.join(manifest["raw_files"][0].as_str().unwrap());
        let before = fs::read(&raw)?;
        let link = match location {
            "root" => kb.join("raw"),
            "month" => raw.parent().unwrap().to_owned(),
            "snapshot" => raw.clone(),
            _ => raw.with_file_name(format!(
                ".{}.engram-tmp.{}",
                raw.file_name().unwrap().to_str().unwrap(),
                std::process::id()
            )),
        };
        let target = sandbox.path().join("unmanaged");
        if location == "temporary" {
            fs::write(&target, &before)?;
        } else {
            fs::rename(&link, &target)?;
        }
        let external = if matches!(location, "root" | "month") {
            target.join(raw.strip_prefix(&link)?)
        } else {
            target.clone()
        };
        std::os::unix::fs::symlink(&target, &link)?;
        let result = run_build(&cfg, &kb, &BuildOptions::default());
        assert_eq!(fs::read(&external)?, before, "{location} wrote outside raw");
        assert!(link.is_symlink(), "{location} link was replaced");
        assert!(result.is_err(), "{location} link was accepted");
        fs::remove_file(&link)?;
        if location != "temporary" {
            fs::rename(&target, &link)?;
        }
        run_build(&cfg, &kb, &BuildOptions::default())?;
        assert!(fs::read_to_string(&raw)?.contains("Updated session title"));
        assert!(!system.join("build.intent").exists());
    }
    Ok(())
}

#[test]
fn live_batch_waits_for_snapshots_and_rolls_back_failed_writes() {
    assert_atomic_batch(137);
}

#[test]
fn concurrent_topic_planning_preserves_atomicity_and_retry() {
    assert_atomic_batch(273);
    // All CPU work may run on the same thread that drives the transaction.
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
        .install(|| assert_atomic_batch(256));
}

fn assert_atomic_batch(count: usize) {
    let sandbox = TempDir::new().unwrap();
    let kb = sandbox.path().join("kb");
    let sources = sandbox.path().join("sources");
    fs::create_dir(&sources).unwrap();
    let cfg = Config {
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: sources.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    let write_sources = |word: &str| {
        for i in 0..count {
            fs::write(
                sources.join(format!("rollout-live-{i}.jsonl")),
                format!(r#"{{"type":"session_meta","timestamp":1765000000,"payload":{{"id":"live-{i}"}}}}
{{"type":"event_msg","timestamp":1765000001,"payload":{{"type":"user_message","message":"{word} title {i}"}}}}
"#),
            ).unwrap();
        }
    };
    let counts =
        || {
            let db = Database::open_readonly(&kb).unwrap();
            db.conn.query_row(
            "SELECT (SELECT count(*) FROM file_cache), (SELECT count(*) FROM source_records),
                    (SELECT count(*) FROM sessions), (SELECT count(*) FROM sessions_fts)",
            [], |r| Ok([r.get::<_, usize>(0)?, r.get(1)?, r.get(2)?, r.get(3)?])
        ).unwrap()
        };
    let opts = BuildOptions::default();
    write_sources("Original");
    fs::create_dir_all(kb.join("raw")).unwrap();
    let raw = kb.join(engram::builder::raw_snapshot_rel_path(
        "codex:live-0",
        1765000001.0,
    ));
    let blocked = raw.parent().unwrap();
    fs::write(blocked, "unrelated").unwrap();
    run_build(&cfg, &kb, &opts).unwrap_err();
    assert_eq!(fs::read_to_string(blocked).unwrap(), "unrelated");
    assert_eq!(counts(), [0; 4]);
    let intent = kb.join("_system/build.intent");
    assert!(intent.is_file());
    assert!(Database::open_readonly(&kb)
        .unwrap()
        .ensure_consistent_for_read(&kb)
        .is_err());
    fs::remove_file(blocked).unwrap();
    assert_eq!(run_build(&cfg, &kb, &opts).unwrap().sessions_total, count);
    assert_eq!(counts(), [count; 4]);
    assert!(!intent.exists());

    // A clean source inventory must not mask a missing managed snapshot.
    let original = fs::read(&raw).unwrap();
    assert_eq!(run_build(&cfg, &kb, &opts).unwrap().sessions_upserted, 0);
    fs::remove_file(&raw).unwrap();
    let repair = run_build(&cfg, &kb, &opts).unwrap();
    assert_eq!(repair.files_skipped_cached, count);
    assert_eq!(repair.sessions_upserted, count);
    assert_eq!(fs::read(&raw).unwrap(), original);
    assert_eq!(run_build(&cfg, &kb, &opts).unwrap().sessions_upserted, 0);

    // A late SQL failure must join any pending file writes. Readers cannot
    // see a partial generation, and retry repairs it without starting over.
    write_sources("Revised");
    let sql = |s| {
        Connection::open(kb.join("_system/engram.db"))
            .unwrap()
            .execute_batch(s)
            .unwrap()
    };
    sql(
        "CREATE TRIGGER stop_upsert AFTER UPDATE ON sessions WHEN new.doc_id=100
         BEGIN SELECT RAISE(ABORT, 'blocked session'); END;",
    );
    let err = run_build(&cfg, &kb, &opts).unwrap_err();
    assert!(format!("{err:#}").contains("blocked session"), "{err:#}");
    assert!(intent.is_file());
    assert_eq!(counts(), [count; 4]);
    let titles = |keyword: &str| {
        Database::open_readonly(&kb)
            .unwrap()
            .conn
            .query_row(
                "SELECT count(*) FROM sessions WHERE title LIKE ?1",
                [format!("{keyword}%")],
                |r| r.get::<_, usize>(0),
            )
            .unwrap()
    };
    assert_eq!(titles("Original"), count);
    sql("DROP TRIGGER stop_upsert");
    assert_eq!(run_build(&cfg, &kb, &opts).unwrap().sessions_total, count);
    assert_eq!(titles("Revised"), count);
    assert!(!intent.exists());
}

#[test]
fn initial_wiki_links_respect_unmanaged_page_collisions_and_equal_timestamps() {
    let sandbox = TempDir::new().unwrap();
    let sources = sandbox.path().join("sources");
    fs::create_dir(&sources).unwrap();
    let mut cfg = Config {
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: sources.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    cfg.clustering.min_sessions_per_topic = 1000;
    for i in 0..140 {
        fs::write(sources.join(format!("rollout-link-{i}.jsonl")), format!(
            r#"{{"type":"session_meta","timestamp":1765000000,"payload":{{"id":"link-{i}"}}}}
{{"type":"event_msg","timestamp":1765000001,"payload":{{"type":"user_message","message":"Rust testing {i}"}}}}
"#)).unwrap();
    }
    let stem = format!("archive-{}", engram::builder::format_ym(1765000001.0));
    let owner = "# My own archive\n";
    for force in [false, true] {
        let kb = sandbox.path().join(format!("kb-{force}"));
        let wiki = kb.join("wiki");
        fs::create_dir_all(&wiki).unwrap();
        let manual = wiki.join(format!("{stem}.md"));
        fs::write(&manual, owner).unwrap();
        let opts = BuildOptions {
            force,
            ..BuildOptions::default()
        };
        run_build(&cfg, &kb, &opts).unwrap();
        assert_eq!(fs::read_to_string(&manual).unwrap(), owner);
        let slug = format!("{stem}-2");
        assert!(wiki.join(format!("{slug}.md")).is_file());
        let db = Database::open_readonly(&kb).unwrap();
        let rows = db.load_all_sessions().unwrap();
        assert_eq!(rows.len(), 140);
        assert!(rows
            .iter()
            .all(|s| s.wiki_pages.as_slice() == std::slice::from_ref(&slug)));
        let pages = db.load_topics(true).unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].slug, slug);
        let ids: Vec<_> = rows.iter().map(|s| s.canonical_id.clone()).collect();
        assert_eq!(pages[0].sessions, ids);
    }
}

#[test]
fn sqlite_page_selection_only_applies_to_new_databases() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let root = temp.path();
    let sources = root.join("sources");
    let small = root.join("small");
    let large = root.join("large");
    fs::create_dir(&sources)?;
    let cfg = Config {
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: sources.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    let add = |i| {
        fs::write(
            sources.join(format!("rollout-page-{i}.jsonl")),
            format!(
                r#"{{"type":"session_meta","timestamp":1765000000,"payload":{{"id":"page-{i}"}}}}
{{"type":"event_msg","timestamp":1765000001,"payload":{{"type":"user_message","message":"A test note {i}"}}}}
"#
            ),
        )
    };
    let check = |path: &Path, count| -> anyhow::Result<u32> {
        let db = Database::open_readonly_at_path(path)?;
        assert_eq!(db.count_sessions()?, count);
        assert_eq!(
            db.conn
                .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
            "ok"
        );
        Ok(db.conn.query_row("PRAGMA page_size", [], |r| r.get(0))?)
    };
    add(0)?;
    let live = small.join("_system/engram.db");
    run_build(&cfg, &small, &BuildOptions::default())?;
    let initial = check(&live, 1)?;
    for i in 1..1024 {
        add(i)?;
    }
    run_build(&cfg, &small, &BuildOptions::default())?;
    assert_eq!(check(&live, 1024)?, initial);
    run_build(&cfg, &large, &BuildOptions::default())?;
    assert_eq!(check(&large.join("_system/engram.db"), 1024)?, 16384);
    let force = BuildOptions {
        force: true,
        ..Default::default()
    };
    run_build(&cfg, &small, &force)?;
    assert_eq!(check(&small.join("_system/engram.db.bak"), 1024)?, initial);
    assert_eq!(check(&live, 1024)?, 16384);
    assert_eq!(
        run_build(&cfg, &small, &BuildOptions::default())?.sessions_upserted,
        0
    );
    Ok(())
}
#[test]
fn large_fts_batches_preserve_every_chunk_in_message_order() -> anyhow::Result<()> {
    use engram::db::chunk_text_slices;
    use engram::model::CleanSession;
    use engram::redact::Redactor;
    use engram::tokenizer::Tokenizer;
    let dir = TempDir::new()?;
    let mut db = Database::open(dir.path())?;
    let tokenizer = Tokenizer::new(&[], &[]);
    let mut sessions = Vec::new();
    let mut expected = Vec::new();
    let lengths = [
        24_000, 24_001, 32_768, 32_769, 96_000, 131_072, 131_073, 170_000,
    ];
    for (i, total) in lengths.into_iter().enumerate() {
        // Split the middle across messages, empty windows, non-ASCII offsets
        // and the last partial batch. Count the joining newline separately.
        let first = format!("{}InitialMarker {}", "λ".repeat(11_900), " ".repeat(400));
        let last = format!("ClosingMarker {}", "Ω".repeat(11_840));
        let asst = if i < 2 {
            vec![format!(
                "{}EdgeMarker{}",
                "Ω".repeat(11_998),
                " ".repeat(total - 12_008)
            )]
        } else {
            let n = total - first.chars().count() - last.chars().count() - 3;
            let mid: String = "  BlockValue42[]🧩 ".chars().cycle().take(n).collect();
            vec![first, mid, String::new(), last]
        };
        assert_eq!(asst.join("\n").chars().count(), total);
        if total > 24_000 {
            let mut base = 0;
            for (msg, body) in asst.iter().enumerate() {
                let text = body.chars().collect::<Vec<_>>();
                let from = 11_800usize.saturating_sub(base);
                let to = (total - 11_800).saturating_sub(base).min(text.len());
                base += text.len() + 1;
                if to <= from {
                    continue;
                }
                let middle = text[from..to].iter().collect::<String>();
                for (start, end, raw) in chunk_text_slices(&middle, 4_000, 200) {
                    let tokens = Redactor::redact_inplace(&tokenizer.tokenize_for_fts(raw));
                    if !tokens.is_empty() {
                        expected.push((i + 1, msg, from + start, from + end, tokens));
                    }
                }
            }
        }
        let session = CleanSession {
            canonical_id: format!("codex:{i:02}"),
            id: i.to_string(),
            title: "long body".into(),
            title_src: "user".into(),
            cwd: "/demo".into(),
            start: 1.,
            end: 2.,
            msgs: asst.len(),
            prompts: vec![],
            asst,
            agent: "codex".into(),
            source_path: format!("file{i}"),
            raw_chars: total,
            tokens: 0,
            conclusions: vec![],
            artifacts: vec![],
            tags: vec![],
            entities: vec![],
            content_hash: format!("record{i}"),
        };
        sessions.push((session, format!("raw/{i}.md"), vec![]));
    }
    assert!(expected.len() > 64);
    for _ in 0..2 {
        db.commit_incremental_atomically(&[], &[], &[], &sessions, &tokenizer)?;
        let mut stmt=db.conn.prepare(
            "SELECT c.doc_id,c.msg_idx,c.char_start,c.char_end,f.body_tok FROM session_chunks c
             JOIN sessions_fts f ON f.rowid=-c.chunk_id WHERE c.role='assistant' ORDER BY c.chunk_id",
        )?;
        let actual = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<Vec<(usize, usize, usize, usize, String)>>>()?;
        assert_eq!(actual.len(), expected.len());
        for (chunk, reference) in actual.iter().zip(&expected) {
            assert_eq!(chunk, reference);
        }
        let n: usize = db
            .conn
            .query_row("SELECT count(*) FROM sessions_fts", [], |r| r.get(0))?;
        assert_eq!(n, expected.len() + sessions.len());
    }
    Ok(())
}

#[test]
fn mixed_incremental_winners_keep_canonical_write_order_and_snapshot_bytes() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let sources = temp.path().join("source");
    let incremental = temp.path().join("incremental");
    let fresh = temp.path().join("fresh");
    fs::create_dir(&sources)?;
    let cfg = Config {
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: sources.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    let source = |i: usize, label: &str| sources.join(format!("rollout-{i:03}-{label}.jsonl"));
    let write = |i: usize, label: &str, edited| {
        let time = if label == "retained" {
            1764000000
        } else {
            1765000000
        };
        let mut text = format!(
            r#"{{"type":"session_meta","timestamp":{time},"payload":{{"session_id":"merged-{i:03}","cwd":"/demo"}}}}
{{"type":"event_msg","timestamp":{time},"payload":{{"type":"user_message","message":"检查 {label} 文档 {i}"}}}}
"#
        );
        if edited {
            text.push_str(concat!(
                r#"{"type":"response_item","timestamp":1766000000,"payload":{"type":"message","role":"assistant","content":"完成修改，保留旧版编号。 "}}"#,
                "\n"
            ));
        }
        fs::write(source(i, label), text)
    };
    for i in 0..156 {
        write(i, "main", false)?;
        if i % 11 == 1 && i != 155 {
            write(i, "retained", false)?;
        }
    }
    let options = BuildOptions::default();
    run_build(&cfg, &incremental, &options)?;
    let db_path = incremental.join("_system/engram.db");
    Connection::open(&db_path)?.execute_batch(
        "CREATE TABLE update_log (cid TEXT NOT NULL);
         CREATE TRIGGER log_winners AFTER UPDATE OF content_hash ON sessions
         BEGIN INSERT INTO update_log VALUES (new.canonical_id); END;",
    )?;
    for i in (0..155).rev() {
        write(i, "main", true)?;
    }
    fs::remove_file(source(155, "main"))?;
    let changed = run_build(&cfg, &incremental, &options)?;
    assert_eq!(changed.sessions_total, 155);
    assert_eq!(changed.sessions_upserted, 155);
    let db = Database::open_readonly(&incremental)?;
    let order = db
        .conn
        .prepare("SELECT cid FROM update_log ORDER BY rowid")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(order.len(), 155);
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]));
    run_build(&cfg, &fresh, &options)?;
    let rows = db.load_all_sessions()?;
    let contents = |db: &Database| -> rusqlite::Result<Vec<Vec<rusqlite::types::Value>>> {
        let mut stmt = db.conn.prepare(
            "SELECT s.*, f.* FROM sessions s JOIN sessions_fts f
            ON f.rowid=s.doc_id ORDER BY s.canonical_id",
        )?;
        let columns = stmt.column_count();
        let records = stmt.query_map([], |row| (0..columns).map(|i| row.get(i)).collect())?;
        records.collect()
    };
    let actual = contents(&db)?;
    assert_eq!(actual.len(), 155);
    assert_eq!(actual, contents(&Database::open_readonly(&fresh)?)?);
    for row in rows {
        assert_eq!(
            fs::read(incremental.join(&row.raw_md_path))?,
            fs::read(fresh.join(&row.raw_md_path))?
        );
    }
    Ok(())
}

#[test]
fn bulk_updates_match_fresh_topic_tags_and_fts_with_retained_rows() -> anyhow::Result<()> {
    let temp = TempDir::new()?;
    let sources = temp.path().join("source");
    let incremental = temp.path().join("incremental");
    let fresh = temp.path().join("fresh");
    fs::create_dir(&sources)?;
    let mut cfg = Config {
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: sources.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    cfg.clustering.min_sessions_per_topic = 4;
    cfg.clustering.max_topic_df_ratio = 0.6;
    let write = |i: usize, changed: bool| {
        let label = if changed {
            ["storage", "geometry", "catalogue"][i % 3]
        } else {
            ["BuilderKit", "storage", "Lexicon", "Scanner", "geometry"][i % 5]
        };
        let ending = if changed {
            "new prompts and new titles"
        } else {
            "prior"
        };
        let ts = 1_765_000_001 + i % 3 + usize::from(changed);
        fs::write(
            sources.join(format!("rollout-{i}.jsonl")),
            format!(
                r#"{{"type":"session_meta","timestamp":1765000000,"payload":{{"id":"topic-{i}"}}}}
{{"type":"event_msg","timestamp":{ts},"payload":{{"type":"user_message","message":"{label} {label} {ending} {i}"}}}}
"#
            ),
        )
    };
    let stored = |root: &Path| -> anyhow::Result<Vec<Vec<String>>> {
        let db = Database::open_readonly(root)?;
        let mut query = db.conn.prepare(
            "SELECT s.canonical_id,s.tags_json,s.entities_json,s.wiki_pages_json,f.title_tok,
                    f.tags_tok,f.prompts_tok FROM sessions s JOIN sessions_fts f ON f.rowid=s.doc_id
             ORDER BY s.canonical_id",
        )?;
        let rows = query.query_map([], |r| (0..7).map(|col| r.get(col)).collect())?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    for i in 0..144 {
        write(i, false)?;
    }
    let options = BuildOptions::default();
    run_build(&cfg, &incremental, &options)?;
    let previous = stored(&incremental)?;
    for i in (0..144).step_by(2) {
        write(i, true)?;
    }
    let changed = run_build(&cfg, &incremental, &options)?;
    assert_eq!(changed.sessions_upserted, 72);
    run_build(&cfg, &fresh, &options)?;
    let actual = stored(&incremental)?;
    assert_eq!(actual.len(), 144);
    assert!(actual.iter().any(|row| !row[5].is_empty()));
    assert!(actual.iter().zip(previous).any(|(a, b)| a[5] != b[5]));
    assert_eq!(actual, stored(&fresh)?);
    Ok(())
}
