use engram::adapters::{dependency_signature, iter_sessions_checked};
use engram::builder::{has_unindexed_changes, run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::Database;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn header(id: &str) -> Value {
    json!({"version":4, "id":id, "cwd":"/project", "createdAt":1780000000000_i64,
        "isSeeded":false, "delegationDepth":0})
}

fn prompt() -> Value {
    json!({"role":"user", "source":{"kind":"user"},
        "content":[{"type":"text","text":"Inspect the shared SQLite prefix"}]})
}

// Compact fixture for the DSH session_heads / session_events view contract.
fn store(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE session_heads(session_id TEXT, header TEXT, head_segment_id INTEGER,
                                    inherited_count INTEGER, event_count INTEGER);
         CREATE TABLE segment_paths(segment_id INTEGER, member_id INTEGER, end_seq INTEGER);
         CREATE TABLE events(segment_id INTEGER, seq INTEGER, type TEXT, time INTEGER,
                             codec INTEGER, data);
         CREATE VIEW session_events AS
           SELECT h.session_id, e.* FROM session_heads h
           JOIN segment_paths p ON p.segment_id=h.head_segment_id
           JOIN events e ON e.segment_id=p.member_id AND e.seq < p.end_seq;
         INSERT INTO segment_paths VALUES(1,1,100);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO session_heads VALUES ('root',?1,1,0,1)",
        [header("root").to_string()],
    )
    .unwrap();
    db
}

#[test]
fn dsh_migrated_jsonl_and_live_sqlite_share_one_searchable_session() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let kb = tmp.path().join("kb");
    fs::create_dir_all(root.join(".segments")).unwrap();
    let db = store(&root.join(".segments/sessions.sqlite"));
    db.execute(
        "INSERT INTO events VALUES(1,0,'user/message',1780000000000,0,?1)",
        [prompt().to_string()],
    )
    .unwrap();
    let mut h = header("root");
    h["type"] = json!("session");
    let event = json!({"type":"user/message","seq":0,"data":prompt()});
    fs::write(root.join("session.v4.jsonl"), format!("{h}\n{event}\n")).unwrap();
    let cfg = Config {
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "dsh".into(),
            root: root.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    let build = || run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    let first = build();
    assert_eq!((first.files_parsed, first.sessions_total), (2, 1));
    assert!(!has_unindexed_changes(&cfg, &kb).unwrap());
    db.execute_batch("UPDATE session_heads SET event_count=2;
        INSERT INTO events VALUES (1,1,'session/title',1780000001000,0,'{\"title\":\"WAL update\"}');").unwrap();
    assert!(has_unindexed_changes(&cfg, &kb).unwrap());
    let updated = build();
    assert_eq!(
        (
            updated.files_parsed,
            updated.files_skipped_cached,
            updated.sessions_total
        ),
        (1, 1, 1)
    );
    let session = Database::open_readonly(&kb)
        .unwrap()
        .get_session_by_id_or_prefix("dsh:root")
        .unwrap()
        .unwrap();
    assert_eq!(session.title, "WAL update");
    assert_eq!(session.prompts.len(), 1);
}

#[test]
fn dsh_sqlite_reads_wal_fork_and_mixed_codecs_without_modifying_store() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("sessions.sqlite");
    let db = store(&path);
    let mut fork = header("fork");
    fork["isSeeded"] = json!(true);
    db.execute(
        "INSERT INTO session_heads VALUES ('fork',?1,2,1,3)",
        [fork.to_string()],
    )
    .unwrap();
    db.execute_batch(
        "INSERT INTO segment_paths VALUES(2,1,1),(2,2,100);
         UPDATE session_heads SET event_count=2 WHERE session_id='root';
         INSERT INTO events VALUES(1,1,'session/title',1780000001000,0,'{\"title\":\"Root only\"}');
         INSERT INTO events VALUES(2,1,'session/end-seed',1780000002000,0,'{\"inherited\":true}');",
    )
    .unwrap();
    db.execute(
        "INSERT INTO events VALUES(1,0,'user/message',1780000000000,0,?1)",
        [prompt().to_string()],
    )
    .unwrap();
    let answer = json!({"turn":1,"step":1,"stream":[], "message":{"role":"assistant",
        "content":[{"type":"text","text":"A fork keeps the inherited messages."}]}});
    let compressed = zstd::bulk::compress(answer.to_string().as_bytes(), 3).unwrap();
    db.execute(
        "INSERT INTO events VALUES(2,2,'assistant/message',1780000003000,1,?1)",
        [compressed],
    )
    .unwrap();
    let wal = tmp.path().join("sessions.sqlite-wal");
    let before = fs::read(&wal).unwrap();
    let signature = dependency_signature(&path, "dsh");
    let raw = iter_sessions_checked(&path, Some("dsh")).unwrap();
    assert_eq!(fs::read(wal).unwrap(), before);
    assert_eq!(signature, dependency_signature(&path, "dsh"));
    assert_eq!(raw.len(), 2);
    let root = raw.iter().find(|s| s.id == "root").unwrap();
    let child = raw.iter().find(|s| s.id == "fork").unwrap();
    assert_eq!(root.agent, "dsh");
    assert_eq!(root.title, "Root only");
    assert_eq!(root.prompts, ["Inspect the shared SQLite prefix"]);
    assert_eq!(child.prompts, root.prompts);
    assert_ne!(child.title, root.title);
    assert_eq!(child.asst, ["A fork keeps the inherited messages."]);
    assert_eq!(child.end, 1780000003.0);
    assert_eq!(child.path, path.to_string_lossy());

    for sql in [
        "UPDATE events SET data=x'00' WHERE codec=1",
        "UPDATE events SET codec=255 WHERE codec=1",
        "DELETE FROM events WHERE seq=2",
    ] {
        db.execute_batch(sql).unwrap();
        assert_ne!(signature, dependency_signature(&path, "dsh"));
        assert!(iter_sessions_checked(&path, Some("dsh")).is_err());
    }
}

#[test]
fn dsh_sqlite_verifies_cold_locator_checksum_and_identity() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("sessions.sqlite");
    let db = store(&path);
    db.execute_batch(
        "CREATE TABLE cold_segments(segment_id INTEGER, archive TEXT, sha256 TEXT, bytes INTEGER);
         INSERT INTO events VALUES(1,0,'user/message',1780000000000,254,x'');",
    )
    .unwrap();
    let uuid = "9087c62d-24c4-43c6-a967-a63577ca9183";
    let cold = tmp.path().join("sessions.sqlite.cold");
    fs::create_dir(&cold).unwrap();
    let archive = cold.join(format!("{uuid}.jsonl.zst"));
    let event = json!({"type":"user/message","time":1780000000000_i64,
        "surfaceOp":"append","seq":0,"data":prompt()});
    let body = format!("{}\n{event}\n", header("root"));
    let bytes = zstd::bulk::compress(body.as_bytes(), 12).unwrap();
    fs::write(&archive, &bytes).unwrap();
    db.execute(
        "INSERT INTO cold_segments VALUES (1,?1,?2,?3)",
        params![uuid, format!("{:x}", Sha256::digest(&bytes)), bytes.len()],
    )
    .unwrap();
    let raw = iter_sessions_checked(&path, Some("dsh")).unwrap();
    assert_eq!(raw[0].prompts, ["Inspect the shared SQLite prefix"]);
    assert_eq!(raw[0].id, "root");

    let signature = dependency_signature(&path, "dsh");
    fs::remove_file(&archive).unwrap();
    assert_ne!(signature, dependency_signature(&path, "dsh"));
    assert!(iter_sessions_checked(&path, Some("dsh")).is_err());
    #[cfg(unix)]
    {
        let linked = tmp.path().join("linked");
        fs::write(&linked, &bytes).unwrap();
        std::os::unix::fs::symlink(&linked, &archive).unwrap();
        assert!(iter_sessions_checked(&path, Some("dsh")).is_err());
        fs::remove_file(&archive).unwrap();
    }
    fs::write(&archive, &bytes).unwrap();
    for sql in [
        "UPDATE session_heads SET event_count=2",
        "UPDATE session_heads SET event_count=1,session_id='fake',header=json_set(header,'$.id','fake')",
        "UPDATE session_heads SET session_id='root',header=json_set(header,'$.id','root');
         UPDATE cold_segments SET sha256='bad'",
    ] {
        db.execute_batch(sql).unwrap();
        assert!(iter_sessions_checked(&path, Some("dsh")).is_err(), "{sql}");
    }
    db.execute(
        "UPDATE cold_segments SET archive='../other', sha256=?1",
        [format!("{:x}", Sha256::digest(&bytes))],
    )
    .unwrap();
    let err = iter_sessions_checked(&path, Some("dsh")).unwrap_err();
    assert!(err.to_string().contains("UUID"));
}
