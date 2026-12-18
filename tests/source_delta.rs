//! Audit actual writes to a shared history's source rows, independently of
//! session-level indexing statistics.
use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::Database;
use rusqlite::{params, Connection};
use serde_json::json;
use std::path::Path;
use tempfile::TempDir;

fn insert(db: &Connection, id: &str, n: i64, text: &str) {
    let (kind, payload) = if n == 1 {
        ("userMessage", json!({"content":text}))
    } else {
        ("agentMessage", json!({"text":text,"phase":"final_answer"}))
    };
    db.execute(
        "INSERT INTO thread_items VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            id,
            kind,
            1_795_500_000_000_i64 + n * 1000,
            n,
            payload.to_string()
        ],
    )
    .unwrap();
}

fn build(cfg: &Config) -> usize {
    let result = run_build(
        cfg,
        Path::new(&cfg.kb_root),
        &BuildOptions {
            quiet: true,
            ..BuildOptions::default()
        },
    )
    .unwrap();
    assert_eq!(result.files_failed, 0, "{:?}", result.warnings);
    result.source_record_changes
}

struct Fixture {
    history: Connection,
    state: Connection,
    cfg: Config,
    kb: Database,
}

impl Fixture {
    fn new(root: &Path) -> Self {
        let path = root.join("thread_history_1.sqlite");
        let history = Connection::open(&path).unwrap();
        history.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA wal_autocheckpoint=0;
             CREATE TABLE thread_items(thread_id TEXT, item_type TEXT, created_at_ms INTEGER,
                 rollout_ordinal INTEGER, item_json TEXT, PRIMARY KEY(thread_id, rollout_ordinal));",
        ).unwrap();
        for (id, answer) in [
            ("alpha", "Check the worker queue."),
            ("beta", "The blue route references MossValue73! here."),
            ("stable", "Keep this record untouched."),
        ] {
            insert(&history, id, 1, &format!("Review {id}"));
            insert(&history, id, 2, answer);
        }
        let state = Connection::open(root.join("state_8.sqlite")).unwrap();
        state
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE threads(id TEXT PRIMARY KEY, cwd TEXT, source TEXT);
                 INSERT INTO threads VALUES ('alpha','/demo','cli'), ('beta','/demo','cli'),
                                             ('stable','/demo','cli');",
            )
            .unwrap();
        let cfg = Config {
            kb_root: root.join("kb").to_string_lossy().into_owned(),
            sources_only: true,
            sources: vec![SourceConfig {
                agent: "codex".into(),
                root: path.to_string_lossy().into_owned(),
            }],
            ..Config::default()
        };
        build(&cfg);
        let kb = Database::open(Path::new(&cfg.kb_root)).unwrap();
        assert_eq!(kb.load_all_canonical_ids_in_sources().unwrap().len(), 3);
        // The builder opens a separate connection, so TEMP triggers would
        // miss its writes. Both the table and triggers live only in this TempDir.
        kb.conn
            .execute_batch(
                "CREATE TABLE source_audit(op TEXT NOT NULL, canonical_id TEXT NOT NULL);
                 CREATE TRIGGER audit_insert AFTER INSERT ON source_records BEGIN
                     INSERT INTO source_audit VALUES ('INSERT', NEW.canonical_id);
                 END;
                 CREATE TRIGGER audit_update AFTER UPDATE ON source_records BEGIN
                     INSERT INTO source_audit VALUES ('UPDATE', NEW.canonical_id);
                 END;
                 CREATE TRIGGER audit_delete AFTER DELETE ON source_records BEGIN
                     INSERT INTO source_audit VALUES ('DELETE', OLD.canonical_id);
                 END;",
            )
            .unwrap();
        Self {
            history,
            state,
            cfg,
            kb,
        }
    }

    #[track_caller]
    fn refresh(&self, expected: &[&str]) {
        let writes = build(&self.cfg);
        let events = self
            .kb
            .conn
            .prepare(
                "SELECT op || ' ' || canonical_id FROM source_audit ORDER BY canonical_id, rowid",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(events, expected);
        assert_eq!(writes, events.len());
        self.kb
            .conn
            .execute("DELETE FROM source_audit", [])
            .unwrap();
    }
}

#[test]
fn append_and_same_length_rewrite_touch_only_the_edited_thread() {
    let dir = TempDir::new().unwrap();
    let f = Fixture::new(dir.path());
    insert(&f.history, "alpha", 3, "The queue has drained.");
    f.refresh(&["UPDATE codex:alpha"]);

    let changed = f
        .history
        .execute(
            "UPDATE thread_items SET item_json=replace(item_json,'blue','gold')
             WHERE thread_id='beta' AND rollout_ordinal=2",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    f.refresh(&["UPDATE codex:beta"]);

    // The file changed, but none of the indexable messages did.
    f.history
        .execute(
            "INSERT INTO thread_items VALUES ('alpha','toolCall',1795500004000,4,'{}')",
            [],
        )
        .unwrap();
    f.refresh(&[]);
}

#[test]
fn thread_removal_and_state_wal_exclusions_only_delete_or_restore_their_rows() {
    let dir = TempDir::new().unwrap();
    let f = Fixture::new(dir.path());
    f.history
        .execute("DELETE FROM thread_items WHERE thread_id='alpha'", [])
        .unwrap();
    f.refresh(&["DELETE codex:alpha"]);
    insert(&f.history, "alpha", 1, "Review the new queue");
    insert(&f.history, "alpha", 2, "The replacement is ready.");
    f.refresh(&["INSERT codex:alpha"]);

    f.state
        .execute(
            r#"UPDATE threads SET source='{"subagent":"worker"}' WHERE id='beta'"#,
            [],
        )
        .unwrap();
    f.refresh(&["DELETE codex:beta"]);
    insert(&f.history, "beta", 3, "Not visible until restored.");
    f.refresh(&[]);
    f.state
        .execute("UPDATE threads SET source='cli' WHERE id='beta'", [])
        .unwrap();
    f.refresh(&["INSERT codex:beta"]);
}

#[test]
fn newly_identified_secret_updates_the_referencing_thread_but_spares_unrelated_rows() {
    let dir = TempDir::new().unwrap();
    let f = Fixture::new(dir.path());
    let mentions_secret = |id| {
        let row = f.kb.load_winning_source_record(id).unwrap().unwrap();
        row.asst.iter().any(|text| text.contains("MossValue73"))
    };
    assert!(mentions_secret("codex:beta"));
    insert(&f.history, "alpha", 3, "配置 password=MossValue73! 完成。");
    f.refresh(&["UPDATE codex:alpha", "UPDATE codex:beta"]);
    assert!(!mentions_secret("codex:alpha"));
    assert!(!mentions_secret("codex:beta"));
}

#[test]
fn same_thread_newly_masked_and_appended_is_only_written_once() {
    let dir = TempDir::new().unwrap();
    let f = Fixture::new(dir.path());
    insert(&f.history, "beta", 3, "配置 password=MossValue73! 完成。");
    f.refresh(&["UPDATE codex:beta"]);
    let row =
        f.kb.load_winning_source_record("codex:beta")
            .unwrap()
            .unwrap();
    assert!(!row.asst.join("").contains("MossValue73"));
}
