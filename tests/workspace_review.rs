use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{fs, process::Command};
use tempfile::TempDir;

struct Archive {
    root: TempDir,
    db: Connection,
}

impl Archive {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let source = root.path().join("thread_history_1.sqlite");
        let db = Connection::open(&source).unwrap();
        db.execute_batch(
            "CREATE TABLE thread_items(thread_id TEXT, item_type TEXT,
          created_at_ms INTEGER, rollout_ordinal INTEGER, item_json TEXT);",
        )
        .unwrap();
        let cfg = json!({"sources_only":true,"kb_root":root.path().join("kb"),
          "workspace_aliases":{"library":["/work/reader"]},
          "sources":[{"agent":"codex","root":source}]});
        fs::write(root.path().join("cfg.json"), cfg.to_string()).unwrap();
        let a = Self { root, db };
        for id in ["one", "two", "conflict", "generic", "none", "unsafe"] {
            a.insert(
                id,
                "userMessage",
                json!({"content":"核对任务 /wrong/project，password=MossValue73!"}),
            );
        }
        for (id, cwd) in [
            ("one", "/work/reader"),
            ("one", "/work/reader/"),
            ("two", "/work/editor"),
            ("conflict", "/work/reader/plugin"),
            ("conflict", "/work/reader/plugin/"),
            ("conflict", "/work/reader/plugin"),
            ("conflict", "/work/reader-next"),
            ("conflict", "/private/tmp/private-scratch"),
            ("conflict", "/"),
            ("generic", "/"),
            ("unsafe", "/work/reader/not-reliable"),
            ("unsafe", "/work/password=MossValue73!"),
        ] {
            a.insert(
                id,
                "commandExecution",
                json!({"cwd":cwd,"command":"neverExportCommand"}),
            );
        }
        a.run(&["build"]);
        a
    }

    fn insert(&self, id: &str, kind: &str, body: Value) {
        self.db
            .execute(
                "INSERT INTO thread_items VALUES (?1, ?2, 1770000000000,
            (SELECT count(*) FROM thread_items), ?3)",
                params![id, kind, body.to_string()],
            )
            .unwrap();
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_engram"));
        cmd.current_dir(self.root.path())
            .arg("--config")
            .arg("cfg.json")
            .args(args);
        cmd
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = self.cli(args);
        cmd.arg("--json");
        cmd
    }
    fn run(&self, args: &[&str]) -> Value {
        let out = self.cmd(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
    fn write(&self, data: &Value) {
        fs::write(self.root.path().join("sheet.json"), data.to_string()).unwrap();
    }
    fn reject(&self) {
        assert!(!self
            .cmd(&["workspace", "apply", "sheet.json", "--confirm"])
            .output()
            .unwrap()
            .status
            .success());
    }
    fn sheet(&self) -> Value {
        self.run(&["workspace", "review"])
    }
}

fn row<'a>(sheet: &'a mut Value, id: &str) -> &'a mut Value {
    sheet["sessions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|r| r["session_id"] == format!("codex:{id}"))
        .unwrap()
}

#[test]
fn review_only_uses_structured_evidence_and_protects_existing_files() {
    let a = Archive::new();
    let mut sheet = a.run(&[
        "workspace",
        "review",
        "--export",
        "sheet.json",
        "--agent",
        "codex",
    ]);
    assert_eq!(sheet["sessions"].as_array().unwrap().len(), 6);
    assert!(sheet["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["approved"] == false));
    assert!(!sheet.to_string().contains("neverExportCommand"));
    assert!(!sheet.to_string().contains("MossValue73"));
    assert!(!sheet.to_string().contains("not-reliable"));
    assert!(!sheet.to_string().contains("private-scratch"));
    let first = row(&mut sheet, "one");
    assert_eq!(first["cwd"], "/work/reader");
    assert_eq!(first["observations"], 2);
    assert_eq!(first["distinct"], 1);
    assert_eq!(
        first["directories"],
        json!([{"cwd":"/work/reader","observations":2}])
    );
    assert!(first["request"].as_str().unwrap().contains("核对"));
    assert_eq!(
        row(&mut sheet, "conflict")["directories"],
        json!([
            {"cwd":"/work/reader-next","observations":1},
            {"cwd":"/work/reader/plugin","observations":3}
        ])
    );
    for (id, status) in [
        ("generic", "generic"),
        ("conflict", "conflict"),
        ("none", "none"),
        ("unsafe", "unavailable"),
    ] {
        let item = row(&mut sheet, id);
        assert_eq!(item["status"], status);
        assert!(item["cwd"].is_null());
        if id != "conflict" {
            assert_eq!(item["directories"], json!([]));
        }
    }
    assert!(!a
        .cmd(&["workspace", "review", "--export", "sheet.json"])
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(
        a.run(&["workspace", "apply", "sheet.json", "--confirm"])["total"],
        0
    );
    assert!(!a.root.path().join("kb/_system/workspaces.json").exists());
    assert_eq!(
        a.run(&["workspace", "review", "--agent", "claude"])["sessions"],
        json!([])
    );
}

#[test]
fn scoped_review_preserves_global_conflicts_and_never_assigns_a_visible_directory() {
    let a = Archive::new();
    let mut sheet = a.run(&[
        "workspace",
        "review",
        "--cwd",
        "library",
        "--agent",
        "codex",
        "--export",
        "sheet.json",
    ]);
    assert_eq!(
        sheet,
        a.run(&["workspace", "review", "--cwd", "/work/reader/"])
    );
    assert_eq!(sheet["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(row(&mut sheet, "one")["cwd"], "/work/reader");
    let item = row(&mut sheet, "conflict");
    assert_eq!(item["status"], "conflict");
    assert_eq!(item["observations"], 6);
    assert_eq!(item["distinct"], 4);
    assert_eq!(
        item["directories"],
        json!([{"cwd":"/work/reader/plugin","observations":3}])
    );
    assert!(item["cwd"].is_null());
    assert_eq!(item["approved"], false);
    assert_eq!(
        a.run(&["workspace", "apply", "sheet.json", "--confirm"])["total"],
        0
    );
    item["approved"] = json!(true);
    a.write(&sheet);
    a.reject();
    row(&mut sheet, "conflict")["cwd"] = json!("/work/verified");
    a.write(&sheet);
    let applied = a.run(&["workspace", "apply", "sheet.json", "--confirm"]);
    assert_eq!(applied["sessions"][0]["cwd"], "/work/verified");
}

#[test]
fn human_review_lists_only_visible_directories_and_rejects_blank_filters() {
    let a = Archive::new();
    let text = |args: &[&str]| {
        let out = a.cli(args).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let all = text(&["workspace", "review"]);
    assert!(all.contains("/work/reader-next（1 次）"));
    assert!(all.contains("/work/reader/plugin（3 次）"));
    let filtered = text(&["workspace", "review", "--cwd", "library"]);
    assert!(filtered.contains("/work/reader/plugin（3 次）"));
    assert!(!filtered.contains("/work/reader-next"));
    assert!(!a
        .cmd(&["workspace", "review", "--cwd", "  "])
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn batch_is_explicit_validated_atomic_and_individually_undoable() {
    let a = Archive::new();
    let mut sheet = a.sheet();
    // A v1.6.1 checklist did not contain the display-only directory breakdown.
    for item in sheet["sessions"].as_array_mut().unwrap() {
        item.as_object_mut().unwrap().remove("directories");
        item.as_object_mut().unwrap().remove("general");
    }
    row(&mut sheet, "one")["approved"] = json!(true);
    row(&mut sheet, "none")["approved"] = json!(true);
    a.write(&sheet);
    a.reject();
    row(&mut sheet, "none")["cwd"] = json!("/work/manual");
    let mut dup = sheet.clone();
    let copied = row(&mut dup, "one").clone();
    dup["sessions"].as_array_mut().unwrap().push(copied);
    a.write(&dup);
    a.reject();
    assert_eq!(a.run(&["workspace", "list"])["total"], 0);
    a.write(&sheet);
    let plan = a.run(&["workspace", "apply", "sheet.json"]);
    assert_eq!(plan["total"], 2);
    assert_eq!(plan["dry_run"], true);
    assert_eq!(a.run(&["workspace", "list"])["total"], 0);
    let result = a.run(&["workspace", "apply", "sheet.json", "--confirm"]);
    assert_eq!(result["sessions"], plan["sessions"]);
    assert_eq!(result["dry_run"], false);
    a.reject();
    assert_eq!(a.run(&["workspace", "list"])["total"], 2);
    assert_eq!(a.run(&["workspace", "undo", "codex:one"])["bound"], false);
    assert_eq!(
        a.run(&["workspace", "list"])["sessions"][0]["cwd"],
        "/work/manual"
    );
}

#[test]
fn marking_a_batch_as_general_requires_approval_and_removing_prefilled_paths() {
    let a = Archive::new();
    let mut sheet = a.sheet();
    for id in ["one", "none", "conflict"] {
        let item = row(&mut sheet, id);
        assert_eq!(item["general"], false);
        item["general"] = json!(true);
        item["approved"] = json!(id != "conflict");
    }
    a.write(&sheet);
    a.reject();
    assert_eq!(a.run(&["workspace", "list"])["total"], 0);
    row(&mut sheet, "one")
        .as_object_mut()
        .unwrap()
        .remove("cwd");
    a.write(&sheet);
    a.reject();
    row(&mut sheet, "one")["cwd"] = Value::Null;
    a.write(&sheet);
    let plan = a.run(&["workspace", "apply", "sheet.json"]);
    assert_eq!(plan["total"], 2);
    assert_eq!(a.run(&["workspace", "list"])["total"], 0);
    let result = a.run(&["workspace", "apply", "sheet.json", "--confirm"]);
    assert_eq!(result["sessions"], plan["sessions"]);
    assert!(result["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["general"] == true && r["cwd"] == "" && r["bound"] == true));
    assert_eq!(a.sheet()["sessions"].as_array().unwrap().len(), 4);
    a.reject();
    assert_eq!(a.run(&["workspace", "undo", "codex:one"])["general"], false);
    assert_eq!(a.sheet()["sessions"].as_array().unwrap().len(), 5);
}

#[test]
fn stale_review_never_overwrites_updated_content_or_manual_decisions() {
    let a = Archive::new();
    let mut sheet = a.sheet();
    for id in ["one", "two"] {
        row(&mut sheet, id)["approved"] = json!(true);
    }
    a.write(&sheet);
    a.insert("two", "agentMessage", json!({"text":"updated"}));
    a.run(&["build"]);
    a.reject();
    assert_eq!(a.run(&["workspace", "list"])["total"], 0);
    let mut sheet = a.sheet();
    for id in ["one", "two"] {
        row(&mut sheet, id)["approved"] = json!(true);
    }
    a.write(&sheet);
    a.run(&["workspace", "bind", "codex:two", "--cwd", "/work/corrected"]);
    a.reject();
    let list = a.run(&["workspace", "list"]);
    assert_eq!(list["total"], 1);
    assert_eq!(list["sessions"][0]["cwd"], "/work/corrected");
}
