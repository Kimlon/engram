//! Privacy rules protect the entire knowledge base while leaving client logs intact.
use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::db::Database;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;
use walkdir::WalkDir;

const PROJECT: &str = "/work/reader";
const SHARED: &str = "codex:shared";
const IDS: [&str; 7] = [
    "claude:shared",
    "codex:bound",
    "codex:nearby",
    "codex:neighbor",
    "codex:nested",
    "codex:shadow",
    SHARED,
];

fn codex(root: &Path, id: &str, cwd: &str, term: &str) {
    fs::create_dir_all(root).unwrap();
    let meta = json!({"type":"session_meta","timestamp":1765000000,"payload":{"id":id,"cwd":cwd}});
    let user = json!({"type":"event_msg","timestamp":1765000001,
        "payload":{"type":"user_message","message":format!("核对 {term} 的方案")}});
    let reply = json!({"type":"response_item","timestamp":1765000002,
        "payload":{"type":"message","role":"assistant","content":format!("最终决定，{term} 采用本地模式。")}});
    fs::write(
        root.join(format!("rollout-{id}.jsonl")),
        format!("{meta}\n{user}\n{reply}\n"),
    )
    .unwrap();
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    WalkDir::new(root)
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

struct Archive {
    dir: TempDir,
    kb: PathBuf,
    sources: PathBuf,
}

impl Archive {
    fn new(duplicate: bool) -> Self {
        let dir = TempDir::new().unwrap();
        #[cfg(unix)]
        let root = dir.path().canonicalize().unwrap();
        #[cfg(not(unix))]
        let root = dir.path().to_owned();
        let kb = root.join("kb");
        let sources = root.join("sources");
        let logs = sources.join("logs");
        codex(&logs.join("team"), "shared", PROJECT, "quartzprivacy");
        codex(
            &logs.join("team/sub"),
            "nested",
            "/work/reader/ios",
            "nestedproof",
        );
        codex(
            &logs.join("team-more"),
            "nearby",
            "/work/reader-next",
            "nearbyproof",
        );
        codex(&logs.join("team-more"), "bound", "", "boundproof");
        let claude = sources.join("claude.jsonl");
        let turn = json!({"type":"user","timestamp":1765000001,"sessionId":"shared",
            "cwd":"/work/other","message":{"role":"user","content":"otherclientproof"}});
        fs::write(&claude, format!("{turn}\n")).unwrap();

        let history = sources.join("thread_history_1.sqlite");
        let db = Connection::open(&history).unwrap();
        db.execute_batch(
            "CREATE TABLE thread_items(thread_id TEXT, item_type TEXT,
            created_at_ms INTEGER, rollout_ordinal INTEGER, item_json TEXT)",
        )
        .unwrap();
        let mut rows = vec![("shadow", "shadowproof"), ("neighbor", "neighborproof")];
        if duplicate {
            rows.push(("shared", "secondarycopy"));
        }
        for (id, text) in rows {
            db.execute(
                "INSERT INTO thread_items VALUES (?1,'userMessage',1765000001000,1,?2)",
                params![id, json!({"content":text}).to_string()],
            )
            .unwrap();
        }
        drop(db);

        let config: Config = serde_json::from_value(json!({
            "kb_root":kb,"sources_only":true,
            "sources":[{"agent":"codex","root":logs},{"agent":"codex","root":history},
                       {"agent":"claude","root":claude}],
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}
        }))
        .unwrap();
        config.save(Some(&root.join("config.json"))).unwrap();
        let build = run_build(&config, &kb, &BuildOptions::default()).unwrap();
        assert_eq!(build.files_failed, 0, "{:?}", build.warnings);
        let archive = Self { dir, kb, sources };
        archive.assert_absent(&[], &[]);
        archive
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.dir.path())
            .env("HOME", self.dir.path())
            .args(["--config", "config.json"])
            .args(args)
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn reject(&self, args: &[&str]) {
        let out = self.run(args);
        assert!(!out.status.success(), "accepted {args:?}");
    }

    fn apply(&self, rule: &[&str], expected: usize) {
        let original = files(&self.sources);
        let rules = self.json(&["privacy", "list"]);
        let visible = || {
            Database::open_readonly(&self.kb)
                .unwrap()
                .load_all_canonical_ids_in_sessions()
                .unwrap()
        };
        let before = visible();
        let preview = self.json(rule);
        assert_eq!(preview["affected_sessions"], expected, "{preview}");
        assert_eq!(preview["applied"], false);
        assert_eq!(visible(), before, "preview changed the index");
        assert_eq!(self.json(&["privacy", "list"]), rules);
        let result = self.json(&[rule, &["--apply"]].concat());
        assert_eq!(result["affected_sessions"], expected, "{result}");
        assert_eq!(result["applied"], true);
        assert_ne!(self.json(&["privacy", "list"]), rules);
        assert!(files(&self.sources) == original, "client data changed");
    }

    fn assert_absent(&self, ids: &[&str], terms: &[&str]) {
        let db = Database::open_readonly(&self.kb).unwrap();
        let expected: Vec<_> = IDS.into_iter().filter(|id| !ids.contains(id)).collect();
        assert_eq!(db.load_all_canonical_ids_in_sessions().unwrap(), expected);
        assert_eq!(db.load_all_canonical_ids_in_sources().unwrap(), expected);
        for term in terms {
            assert_eq!(fts_count(&db, term), 0, "retained FTS hit for {term}");
        }
        drop(db);
        // Includes raw snapshots, wiki, graph, memories, auxiliary databases
        // and any previous database generation left as engram.db.bak.
        for (path, bytes) in files(&self.kb) {
            for term in terms {
                assert!(
                    !bytes.windows(term.len()).any(|b| b == term.as_bytes()),
                    "retained {term} in {}",
                    path.display()
                );
            }
        }
    }
}

fn fts_count(db: &Database, term: &str) -> usize {
    db.conn
        .query_row(
            "SELECT count(*) FROM sessions_fts WHERE sessions_fts MATCH ?1",
            [term],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn forget_purges_all_source_copies_and_linked_memories_and_never_reimports() {
    let a = Archive::new(true);
    a.json(&["build", "--force", "--json"]);
    assert!(a.kb.join("_system/engram.db.bak").is_file());
    let db = Database::open_readonly(&a.kb).unwrap();
    assert_eq!(
        db.load_source_records_for_canonical(SHARED).unwrap().len(),
        2
    );
    assert!(fts_count(&db, "quartzprivacy") > 0);
    drop(db);

    let hit = a.json(&["search", "quartzprivacy", "--cwd", PROJECT, "--json"]);
    let reference = hit["hits"][0]["reference"].as_str().unwrap();
    a.json(&[
        "memory",
        "add",
        "linked",
        "linkedmemoryproof",
        "--kind",
        "rule",
        "--session",
        SHARED,
        "--at",
        reference,
        "--cwd",
        PROJECT,
    ]);
    let manual = a.json(&[
        "memory",
        "add",
        "manual",
        "keepmanualproof",
        "--kind",
        "rule",
        "--cwd",
        PROJECT,
    ]);
    a.apply(&["privacy", "forget", SHARED], 1);
    let remaining = a.json(&["memory", "list", "--cwd", PROJECT]);
    assert_eq!(remaining.as_array().unwrap().len(), 1);
    assert_eq!(remaining[0]["id"], manual["id"]);

    let removed = [
        "quartzprivacy",
        "secondarycopy",
        "linkedmemoryproof",
        "changedproof",
    ];
    a.assert_absent(&[SHARED], &removed);
    codex(
        &a.sources.join("logs/team"),
        "shared",
        PROJECT,
        "changedproof",
    );
    a.json(&["build", "--json"]);
    a.assert_absent(&[SHARED], &removed);
    a.json(&["build", "--force", "--json"]);
    a.assert_absent(&[SHARED], &removed);
}

#[test]
fn project_exclusion_covers_descendants_manual_bindings_and_new_logs_only_in_scope() {
    let a = Archive::new(false);
    a.json(&[
        "workspace",
        "bind",
        "codex:bound",
        "--cwd",
        PROJECT,
        "--json",
    ]);
    a.apply(&["privacy", "exclude", "--cwd", PROJECT], 3);
    let removed = [SHARED, "codex:nested", "codex:bound"];
    let terms = ["quartzprivacy", "nestedproof", "boundproof", "laterproof"];
    a.assert_absent(&removed, &terms);
    codex(
        &a.sources.join("logs/team-more"),
        "later",
        PROJECT,
        "laterproof",
    );
    a.json(&["build", "--json"]);
    a.assert_absent(&removed, &terms);
    a.json(&["build", "--force", "--json"]);
    a.assert_absent(&removed, &terms);
}

#[test]
fn exclusions_support_exact_source_file_directory_boundaries_and_client() {
    let a = Archive::new(false);
    let team = a.sources.join("logs/team");
    a.apply(&["privacy", "exclude", "--path", team.to_str().unwrap()], 2);
    a.assert_absent(&[SHARED, "codex:nested"], &["quartzprivacy", "nestedproof"]);
    let file = a.sources.join("logs/team-more/rollout-nearby.jsonl");
    a.apply(&["privacy", "exclude", "--path", file.to_str().unwrap()], 1);
    a.assert_absent(
        &[SHARED, "codex:nested", "codex:nearby"],
        &["quartzprivacy", "nestedproof", "nearbyproof"],
    );
    a.apply(&["privacy", "exclude", "--agent", "codex"], 3);
    let terms = [
        "quartzprivacy",
        "nestedproof",
        "nearbyproof",
        "boundproof",
        "shadowproof",
        "neighborproof",
    ];
    a.assert_absent(&IDS[1..], &terms);
    a.json(&["build", "--force", "--json"]);
    a.assert_absent(&IDS[1..], &terms);
}

#[test]
fn rejects_unknown_partial_or_unqualified_ids_before_writing_a_rule() {
    let a = Archive::new(false);
    let original = a.json(&["privacy", "list"]);
    for id in ["codex:missing", "codex:shar", "shared", ""] {
        for apply in [true, false] {
            let mut args = vec!["privacy", "forget", id];
            if apply {
                args.push("--apply");
            }
            a.reject(&args);
        }
    }
    assert_eq!(a.json(&["privacy", "list"]), original);
    a.assert_absent(&[], &[]);
}

#[test]
fn lifting_a_scope_restores_its_sessions_but_never_a_forgotten_identity() {
    let a = Archive::new(true);
    a.apply(&["privacy", "forget", SHARED], 1);
    let after_forget = a.json(&["privacy", "list"]);
    a.apply(&["privacy", "exclude", "--cwd", PROJECT], 1);
    let hidden = ["quartzprivacy", "secondarycopy", "nestedproof"];
    let preview = a.json(&["privacy", "include", "--cwd", PROJECT]);
    assert_eq!(preview["applied"], false);
    a.assert_absent(&[SHARED, "codex:nested"], &hidden);
    let result = a.json(&["privacy", "include", "--cwd", PROJECT, "--apply"]);
    assert_eq!(result["applied"], true);
    assert_eq!(a.json(&["privacy", "list"]), after_forget);
    a.assert_absent(&[SHARED], &hidden[..2]);
    assert!(fts_count(&Database::open_readonly(&a.kb).unwrap(), "nestedproof") > 0);
    a.json(&["build", "--force", "--json"]);
    a.assert_absent(&[SHARED], &hidden[..2]);
}

#[test]
fn missing_corrupt_or_swapped_policy_blocks_queries_and_rebuilds() {
    let a = Archive::new(false);
    let old_policy = a.json(&["privacy", "list"]).to_string();
    a.apply(&["privacy", "forget", SHARED], 1);
    let policy = a.kb.join("_system/privacy.json");
    let saved = fs::read(&policy).unwrap();
    let database = a.kb.join("_system/engram.db");
    let before = fs::read(&database).unwrap();
    for replacement in [None, Some("{"), Some(&old_policy[..])] {
        if let Some(text) = replacement {
            fs::write(&policy, text).unwrap();
        } else {
            fs::remove_file(&policy).unwrap();
        }
        a.reject(&["search", "neighborproof", "--json"]);
        a.reject(&["search", "neighborproof", "--json", "--force-gate"]);
        a.reject(&["build", "--json"]);
        a.reject(&["build", "--force", "--json"]);
        assert!(before == fs::read(&database).unwrap());
        assert_eq!(fs::read_to_string(&policy).ok().as_deref(), replacement);
    }
    fs::write(&policy, saved).unwrap();
    let found = a.json(&["search", "neighborproof", "--json"]);
    assert_eq!(found["hits"][0]["canonical_id"], "codex:neighbor");
    a.assert_absent(&[SHARED], &["quartzprivacy"]);
}

#[test]
fn excluded_workspace_cannot_be_assigned_by_bind_undo_or_batch() {
    let a = Archive::new(false);
    for cwd in [PROJECT, "/work/elsewhere"] {
        a.json(&["workspace", "bind", "codex:nearby", "--cwd", cwd, "--json"]);
    }
    a.apply(&["privacy", "exclude", "--cwd", PROJECT], 2);
    let existing = a.json(&["workspace", "list", "--json"]);
    a.reject(&["workspace", "undo", "codex:nearby"]);
    a.reject(&["workspace", "bind", "codex:nearby", "--cwd", PROJECT]);
    a.reject(&[
        "workspace",
        "bind",
        "codex:bound",
        "--cwd",
        "/work/reader/sub",
    ]);
    let mut sheet = a.json(&["workspace", "review", "--json"]);
    let rows = sheet["sessions"].as_array_mut().unwrap();
    assert!(rows.len() >= 2);
    rows[0]["approved"] = json!(true);
    rows[0]["cwd"] = json!("/work/reader-new");
    rows[1]["approved"] = json!(true);
    rows[1]["cwd"] = json!("/work/reader/sub");
    let path = a.dir.path().join("review.json");
    fs::write(&path, sheet.to_string()).unwrap();
    a.reject(&["workspace", "apply", "review.json"]);
    a.reject(&["workspace", "apply", "review.json", "--confirm"]);
    assert_eq!(a.json(&["workspace", "list", "--json"]), existing);

    sheet["sessions"][1]["cwd"] = json!("/work/reader-new/sub");
    fs::write(path, sheet.to_string()).unwrap();
    let changed = a.json(&["workspace", "apply", "review.json", "--confirm", "--json"]);
    assert_eq!(changed["total"], 2);
}

#[test]
fn blocked_publication_preserves_the_previous_generation_and_policy() {
    let a = Archive::new(false);
    a.apply(&["privacy", "exclude", "--agent", "claude"], 1);
    let snapshot = || {
        let mut bytes = files(&a.kb);
        // Acquiring the exclusive lock updates its owner PID on every attempt.
        bytes.remove(Path::new("_system/build.lock"));
        bytes
    };
    let before = snapshot();
    let index = a.kb.join("index.md");
    let saved = a.dir.path().join("saved-index.md");
    fs::rename(&index, &saved).unwrap();
    fs::create_dir(&index).unwrap();
    a.reject(&["privacy", "forget", SHARED, "--apply"]);
    fs::remove_dir(&index).unwrap();
    fs::rename(saved, index).unwrap();
    let after = snapshot();
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>()
    );
    assert!(after == before);
    assert!(!a.kb.join("_system/staging").exists());
    a.assert_absent(&["claude:shared"], &["otherclientproof"]);
    assert!(fts_count(&Database::open_readonly(&a.kb).unwrap(), "quartzprivacy") > 0);
}

#[test]
fn newly_hidden_duplicate_clears_unchanged_sqlite_copy_and_later_unscoped_copy() {
    let a = Archive::new(false);
    let team = a.sources.join("logs/team");
    a.apply(&["privacy", "exclude", "--path", team.to_str().unwrap()], 2);
    codex(&team, "neighbor", "/work/other", "blockedduplicate");
    codex(
        &a.sources.join("logs/team-more"),
        "shared",
        "",
        "unscopedduplicate",
    );
    let hidden = [SHARED, "codex:nested", "codex:neighbor"];
    let terms = [
        "blockedduplicate",
        "neighborproof",
        "unscopedduplicate",
        "quartzprivacy",
    ];
    a.json(&["build", "--json"]);
    a.assert_absent(&hidden, &terms);
    a.json(&["build", "--force", "--json"]);
    a.assert_absent(&hidden, &terms);
}

#[test]
fn rejects_blocked_backup_sidecar_before_writing_a_policy_or_build_intent() {
    let a = Archive::new(false);
    a.json(&["build", "--force", "--json"]);
    let system = a.kb.join("_system");
    let backup = system.join("engram.db.bak");
    let original = fs::read(&backup).unwrap();
    let sidecar = system.join("engram.db.bak-wal");
    fs::create_dir(&sidecar).unwrap();
    a.reject(&["privacy", "forget", SHARED, "--apply"]);
    assert!(sidecar.is_dir());
    assert!(!system.join("privacy.json").exists());
    assert!(!system.join("build.intent").exists());
    assert!(!system.join("staging").exists());
    assert!(fs::read(backup).unwrap() == original);
    a.assert_absent(&[], &[]);
}
