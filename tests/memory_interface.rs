//! All writes require explicit CLI choices. MCP reads only the verified
//! current subset, never the contents of conflicts or historical records.
use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::mcp::{handle_rpc_checked, RpcError};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use tempfile::TempDir;

struct Archive {
    dir: TempDir,
    project: PathBuf,
    cfg: Config,
}

impl Archive {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        #[cfg(unix)]
        let root = dir.path().canonicalize().unwrap();
        #[cfg(not(unix))]
        let root = dir.path().to_owned();
        let project = root.join("reader");
        let other = root.join("reader-old");
        let nested = other.join("links/library");
        let src = root.join("codex");
        for folder in [&project, &other, &src] {
            fs::create_dir(folder).unwrap();
        }
        for (id, cwd, preference) in [
            ("alpha", &project, "今后 ReaderAlpha 始终保持手动开启。"),
            ("beta", &other, "以后 OtherBeta 必须保持自动开启。"),
            ("gamma", &nested, "今后 OtherNested 默认开启。"),
        ] {
            let turns = [
                json!({"type":"session_meta","timestamp":1765000000,
                    "payload":{"session_id":id,"cwd":cwd}}),
                json!({"type":"response_item","timestamp":1765000001,
                    "payload":{"type":"message","role":"user","content":preference}}),
                json!({"type":"response_item","timestamp":1765000002,
                    "payload":{"type":"message","role":"assistant","phase":"final_answer",
                        "content":"今后 AssistantOnly 始终开启。"}}),
                json!({"type":"response_item","timestamp":1765000003,
                    "payload":{"type":"message","role":"user","content":"这次临时打开 TempToggle。"}}),
            ];
            fs::write(
                src.join(format!("rollout-{id}.jsonl")),
                turns
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n",
            )
            .unwrap();
        }
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":root.join("kb"),"sources_only":true,
            "sources":[{"agent":"codex","root":src}],
            "workspace_aliases":{"reader":[project],"other":[other],"both":[project,other]},
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}
        }))
        .unwrap();
        cfg.save(Some(&dir.path().join("config.json"))).unwrap();
        let summary = run_build(&cfg, cfg.kb_root.as_ref(), &BuildOptions::default()).unwrap();
        assert_eq!(summary.gate.status, "active");
        assert_eq!(summary.sessions_total, 3);
        Self { dir, project, cfg }
    }

    fn memory_file(&self) -> PathBuf {
        PathBuf::from(&self.cfg.kb_root).join("_system/memory.json")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(&self.project)
            .env("HOME", self.dir.path())
            .arg("--config")
            .arg(self.dir.path().join("config.json"))
            .args(args)
            .output()
            .unwrap()
    }

    fn cli(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?} {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn edit(&self, args: &[&str]) -> Value {
        let text = self.cli(&[&["memory"][..], args].concat());
        serde_json::from_str(&text).unwrap()
    }

    fn reject(&self, args: &[&str]) {
        let before = fs::read(self.memory_file()).ok();
        assert!(
            !self.run(&[&["memory"][..], args].concat()).status.success(),
            "{args:?}"
        );
        assert_eq!(fs::read(self.memory_file()).ok(), before);
    }

    fn rpc(&self, args: Value) -> Result<Value, RpcError> {
        handle_rpc_checked(
            &self.cfg,
            self.cfg.kb_root.as_ref(),
            "tools/call",
            &json!({"name":"engram_recall","arguments":args}),
        )
    }

    fn recall(&self, cwd: &str, query: Option<&str>) -> String {
        let mut cli = vec!["recall", "--intent", "memory", "--cwd", cwd];
        let mut args = json!({"cwd":cwd,"intent":"memory"});
        if let Some(q) = query {
            cli.push(q);
            args["query"] = json!(q);
        }
        let text = self.cli(&cli);
        let rpc = self.rpc(args).unwrap();
        assert_eq!(rpc["isError"], false, "{rpc}");
        assert_eq!(
            text.trim_end(),
            rpc["content"][0]["text"].as_str().unwrap().trim_end()
        );
        text
    }
}

#[test]
fn suggestions_are_scoped_to_user_messages_and_require_explicit_confirmation() {
    let a = Archive::new();
    let suggestions = a.edit(&["suggest", "--cwd", "reader"]);
    let candidates = suggestions.as_array().unwrap();
    assert_eq!(candidates.len(), 1, "{suggestions}");
    let item = &candidates[0];
    assert_eq!(item["kind"], "rule");
    assert_eq!(item["session_id"], "codex:alpha");
    let at = item["reference"].as_str().unwrap();
    let text = item["text"].as_str().unwrap();
    assert!(text.contains("ReaderAlpha") && at.starts_with("prompt #") && at.contains('~'));
    assert!(a.cli(&["show", "codex:alpha", "--at", at]).contains(text));
    assert_eq!(a.edit(&["list"]), json!([]));
    assert!(!a.memory_file().exists());

    let add = ["add", "matching", text, "--kind", "rule"];
    let source = ["--session", "codex:alpha", "--at", at];
    a.reject(&[&add[..], &source[..2]].concat());
    a.reject(&[&add[..], &source[2..]].concat());
    a.reject(&[&add[..], &source[..], &["--cwd", "other"]].concat());
    let saved = a.edit(&[&add[..], &source[..]].concat());
    assert_eq!(saved["source"]["reference"], at);
    assert_eq!(saved["status"], "active");
    assert_eq!(a.edit(&["suggest"]), json!([]));
    a.edit(&[
        "add",
        "library",
        "Use DeltaBook",
        "--kind",
        "decision",
        "--cwd",
        "reader",
    ]);
    let before = fs::read(a.memory_file()).unwrap();
    let recalled = a.recall("reader", Some("ReaderAlpha"));
    assert!(
        recalled.contains("ReaderAlpha") && !recalled.contains("DeltaBook"),
        "{recalled}"
    );
    assert!(a.recall("reader", None).contains("DeltaBook"));
    assert!(!a
        .recall("reader", Some("ReaderAlpha MissingWord"))
        .contains("ReaderAlpha"));
    assert!(!a.recall("other", None).contains("ReaderAlpha"));
    assert_eq!(a.edit(&["list", "--cwd", "other"]), json!([]));
    let auto: Value = serde_json::from_str(&a.cli(&["recall", "我的偏好", "--json"])).unwrap();
    assert_eq!(auto["intent"], "memory");
    assert!(auto["text"].as_str().unwrap().contains("DeltaBook"));
    assert!(a
        .cli(&["recall", "--intent", "resume"])
        .contains("DeltaBook"));
    for args in [
        json!({"intent":"memory","cwd":"reader","apply":true,"forget":saved["id"]}),
        json!({"intent":"memory","cwd":"reader","text":"NeverWrite"}),
        json!({"intent":"memory","cwd":"reader","any_term":true}),
    ] {
        assert_eq!(a.rpc(args).unwrap_err().code, -32602);
    }
    assert_eq!(fs::read(a.memory_file()).unwrap(), before);
}

#[test]
fn relative_directories_do_not_match_same_suffix_in_a_different_root() {
    let a = Archive::new();
    fs::create_dir_all(a.project.join("links/library")).unwrap();
    let relative = ["suggest", "--cwd", "links/library"];
    assert_eq!(a.edit(&relative), json!([]));
    let combined = a.edit(&["suggest", "--cwd", "both"]);
    assert_eq!(combined.as_array().unwrap().len(), 3, "{combined}");
    let fields = [
        "add",
        "nested",
        "OnlyInsideReader",
        "--kind",
        "rule",
        "--cwd",
    ];
    a.reject(&[&fields[..], &["both"]].concat());
    a.edit(&[&fields[..], &["links/library"]].concat());
    assert_eq!(
        a.edit(&["list", "--cwd", "./links/library"])[0]["text"],
        "OnlyInsideReader"
    );
    assert_eq!(a.edit(&["list", "--cwd", "other"]), json!([]));
}

#[test]
fn conflicts_revocations_and_forgotten_selections_do_not_become_active_history() {
    let a = Archive::new();
    let first = a.edit(&[
        "add",
        "matching",
        "FirstChoice",
        "--kind",
        "rule",
        "--cwd",
        "reader",
    ]);
    let id = first["id"].as_str().unwrap();
    let rival = a.edit(&["add", "matching", "SecondChoice", "--kind", "rule"]);
    assert_eq!(rival["status"], "conflict");
    assert!(a
        .edit(&["list"])
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["status"] == "conflict"));
    let conflict = a.recall("reader", None);
    assert!(
        !conflict.contains("FirstChoice") && !conflict.contains("SecondChoice"),
        "{conflict}"
    );
    assert!(!a
        .recall("reader", Some("FirstChoice"))
        .contains("FirstChoice"));
    assert_eq!(
        a.edit(&["confirm", id, "--cwd", "reader"])["status"],
        "active"
    );
    let approved = a.recall("reader", None);
    assert!(
        approved.contains("FirstChoice") && !approved.contains("SecondChoice"),
        "{approved}"
    );
    a.reject(&["revoke", id, "--cwd", "other"]);
    assert_eq!(
        a.edit(&["revoke", id, "--cwd", "reader"])["status"],
        "revoked"
    );
    assert!(!a.recall("reader", None).contains("FirstChoice"));
    let latest = a.edit(&[
        "replace",
        id,
        "matching",
        "FinalChoice",
        "--kind",
        "rule",
        "--cwd",
        "reader",
    ]);
    let new_id = latest["id"].as_str().unwrap();
    let text = a.recall("reader", None);
    assert!(
        text.contains("FinalChoice") && !text.contains("FirstChoice"),
        "{text}"
    );
    a.reject(&["forget", new_id]);
    a.reject(&["forget", new_id, "--apply", "--cwd", "other"]);
    a.edit(&["forget", new_id, "--apply", "--cwd", "reader"]);
    assert!(!fs::read_to_string(a.memory_file())
        .unwrap()
        .contains("FinalChoice"));
    let after = a.recall("reader", None);
    for choice in ["FirstChoice", "SecondChoice", "FinalChoice"] {
        assert!(!after.contains(choice), "{after}");
    }
}

#[test]
fn checks_are_live_and_inconclusive_records_never_leak_into_recall() {
    let a = Archive::new();
    let add = ["add", "guide", "GuideMarker", "--kind", "workflow"];
    a.reject(&[&add[..], &["--expires", "2026-02-30"]].concat());
    a.reject(&[&add[..], &["--file", "guide.md", "--commit", "deadbee"]].concat());
    a.reject(&[&add[..], &["--file", "../guide.md"]].concat());
    let guide = a.edit(&[&add[..], &["--file", "guide.md", "--expires", "2099-12-31"]].concat());
    assert_eq!(guide["status"], "pending");
    a.reject(&["confirm", guide["id"].as_str().unwrap()]);
    let empty = a.recall("reader", None);
    assert!(!empty.contains("GuideMarker"));
    fs::write(a.project.join("guide.md"), "test").unwrap();
    let file = a.project.join("Cargo.toml");
    fs::write(&file, "[package]\nversion = \"1.0.0\"\n").unwrap();
    let version = a.edit(&[
        "add",
        "release",
        "VersionMarker",
        "--kind",
        "background",
        "--version-is",
        "1.0.0",
    ]);
    assert_eq!(version["status"], "active");
    let commit = a.edit(&[
        "add",
        "history",
        "CommitMarker",
        "--kind",
        "pitfall",
        "--commit",
        "deadbee",
    ]);
    assert_eq!(commit["status"], "pending");
    let before = fs::read(a.memory_file()).unwrap();
    let live = a.recall("reader", None);
    assert!(
        live.contains("GuideMarker")
            && live.contains("VersionMarker")
            && !live.contains("CommitMarker"),
        "{live}"
    );
    fs::remove_file(a.project.join("guide.md")).unwrap();
    fs::write(&file, "[package]\nversion = \"2.0.0\"\n").unwrap();
    let later = a.recall("reader", None);
    assert!(
        !later.contains("GuideMarker") && !later.contains("VersionMarker"),
        "{later}"
    );
    assert!(a
        .edit(&["list"])
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["status"] == "pending"));
    assert_eq!(fs::read(a.memory_file()).unwrap(), before);
}
