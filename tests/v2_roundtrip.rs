//! End-to-end commands with one local project, its neighbor and isolated
//! snapshots. Even the source logs and the user's home are test fixtures.
use serde_json::{json, Value};
use std::fs;
use std::process::Command;
use tempfile::TempDir;

const KEEP: &str = "codex:manual";
const FORGET: &str = "codex:outdated";
const RULE: &str = "今后 AmberArchive 始终保持手动开启。";
const PRIVATE: &str = "Violetsweepmark";

struct Archive(TempDir);

impl Archive {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let src = root.join("logs");
        let project = root.join("reader");
        let neighbor = root.join("reader-old");
        fs::create_dir(&src).unwrap();
        for (id, cwd, prompt) in [("manual", &project, RULE), ("outdated", &neighbor, PRIVATE)] {
            fs::create_dir(cwd).unwrap();
            let meta = json!({"type":"session_meta","timestamp":1765000000,
                "payload":{"id":id,"cwd":cwd}});
            let user = json!({"type":"event_msg","timestamp":1765000001,
                "payload":{"type":"user_message","message":prompt}});
            fs::write(
                src.join(format!("rollout-{id}.jsonl")),
                format!("{meta}\n{user}\n"),
            )
            .unwrap();
        }
        let cfg = json!({"kb_root":root.join("primary"), "sources_only":true,
            "sources":[{"agent":"codex","root":src}],
            "workspace_aliases":{"reader":[project],"neighbor":[neighbor]},
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}
        });
        fs::write(root.join("config.json"), cfg.to_string()).unwrap();
        let archive = Self(dir);
        let built = archive.json("primary", &["build", "--json"]);
        assert_eq!(built["sessions_total"], 2);
        assert_eq!(built["gate"]["status"], "active");
        archive
    }

    fn cli(&self, kb: &str, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.0.path())
            .env("HOME", self.0.path())
            .args(["--config", "config.json", "--kb", kb])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{kb} {args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, kb: &str, args: &[&str]) -> Value {
        serde_json::from_str(&self.cli(kb, args)).unwrap()
    }

    fn snapshot(&self) -> Value {
        let saved = self.json("primary", &["backup", "snapshot"]);
        assert_eq!(saved["quick_check"], "ok");
        saved
    }

    fn restore(&self, saved: &Value) {
        let restored = self.json("primary", &["restore", "snapshot", "--to", "restored"]);
        assert_eq!(&restored, saved);
    }
}

#[test]
fn confirmed_memory_and_privacy_survive_restore_and_forced_rebuild() {
    let a = Archive::new();
    let log = a.0.path().join("logs/rollout-outdated.jsonl");
    let original = fs::read(&log).unwrap();
    let suggestion = a.json("primary", &["memory", "suggest", "--cwd", "reader"]);
    let candidates = suggestion.as_array().unwrap();
    assert_eq!(candidates.len(), 1);
    let candidate = &candidates[0];
    assert_eq!(candidate["session_id"], KEEP);
    let quote = candidate["text"].as_str().unwrap();
    let at = candidate["reference"].as_str().unwrap();
    assert!(quote.contains("AmberArchive") && at.contains('~'));
    let memory = a.json(
        "primary",
        &[
            "memory",
            "add",
            "matching",
            quote,
            "--kind",
            "rule",
            "--session",
            KEEP,
            "--at",
            at,
            "--cwd",
            "reader",
        ],
    );
    assert_eq!(memory["status"], "active");
    let search = ["search", PRIVATE, "--json"];
    assert_eq!(
        a.json("primary", &search)["hits"][0]["canonical_id"],
        FORGET
    );
    let removed = a.json("primary", &["privacy", "forget", FORGET, "--apply"]);
    assert_eq!(removed["affected_sessions"], 1);
    assert_eq!(removed["sessions_after"], 1);
    let policy = a.json("primary", &["privacy", "list"]);
    assert_eq!(policy["forgotten"].as_array().unwrap().len(), 1);
    assert!(!policy.to_string().contains(FORGET));

    let saved = a.snapshot();
    assert_eq!(saved["sessions"], 1);
    a.restore(&saved);
    // Catch any command accidentally reading the original config's kb_root.
    let id = memory["id"].as_str().unwrap();
    a.json("primary", &["memory", "revoke", id, "--cwd", "reader"]);
    let rebuilt = a.json("restored", &["build", "--force", "--json"]);
    assert_eq!(rebuilt["sessions_total"], 1);
    assert_eq!(rebuilt["files_failed"], 0);
    assert_eq!(a.json("restored", &["privacy", "list"]), policy);
    assert_eq!(a.json("restored", &search)["hits"], json!([]));
    assert_eq!(fs::read(log).unwrap(), original);
    let recall = ["recall", "--intent", "memory", "--cwd", "reader", "--json"];
    let answer = a.json("restored", &recall);
    assert_eq!(answer["intent"], "memory");
    assert!(answer["text"].as_str().unwrap().contains(quote));
    assert!(!a.json("primary", &recall)["text"]
        .as_str()
        .unwrap()
        .contains(quote));
    assert!(!a
        .cli(
            "restored",
            &["recall", "--intent", "memory", "--cwd", "neighbor"]
        )
        .contains(quote));
    let records = a.json("restored", &["memory", "list", "--cwd", "reader"]);
    assert_eq!(records, json!([memory]));
    assert!(a
        .cli("restored", &["show", KEEP, "--at", at])
        .contains(quote));
    let lint = a.json("restored", &["lint", "--json"]);
    for field in ["leak_count", "structural_errors", "io_errors"] {
        assert_eq!(lint[field], 0, "{lint}");
    }
}

#[test]
fn restored_enforcement_uses_the_live_target_and_is_purged_with_its_source() {
    let a = Archive::new();
    let path = a.0.path().join("reader/check.rs");
    fs::write(&path, "fn manual_only() {}").unwrap();
    let edit = |args: &[&str]| {
        a.json(
            "primary",
            &[&["memory", "--cwd", "reader"][..], args].concat(),
        )
    };
    let suggestions = edit(&["suggest"]);
    let at = suggestions[0]["reference"].as_str().unwrap();
    let saved = edit(&[
        "add",
        "manual",
        RULE,
        "--kind",
        "rule",
        "--decay-type",
        "decision",
        "--session",
        KEEP,
        "--at",
        at,
    ]);
    let linked = edit(&[
        "enforce",
        saved["id"].as_str().unwrap(),
        "--kind",
        "test",
        "--target",
        "check.rs",
        "--symbol",
        "manual_only",
    ]);
    let snapshot = a.snapshot();
    a.restore(&snapshot);
    let restored = a.0.path().join("restored/_system/memory.json");
    let bytes = fs::read(&restored).unwrap();
    let check = a.json("restored", &["upgrade-check"]);
    assert_eq!(check["ready"], true, "{check}");
    assert_eq!(check["migration_required"], false);
    a.cli("restored", &["build", "--force", "--quiet"]);
    let list = ["memory", "list", "--cwd", "reader"];
    assert_eq!(a.json("restored", &list), json!([linked]));
    let recall = ["recall", "--intent", "memory", "--cwd", "reader"];
    assert!(!a.cli("restored", &recall).contains(RULE));
    fs::remove_file(path).unwrap();
    assert!(a.cli("restored", &recall).contains(RULE));
    assert_eq!(fs::read(&restored).unwrap(), bytes);
    a.cli("restored", &["privacy", "forget", KEEP, "--apply"]);
    assert_eq!(a.json("restored", &list), json!([]));
    assert!(!fs::read_to_string(&restored).unwrap().contains("check.rs"));
    assert_eq!(
        fs::read(a.0.path().join("primary/_system/memory.json")).unwrap(),
        bytes
    );
}

#[test]
fn feedback_counts_only_explicit_reports_and_restores_independently() {
    let a = Archive::new();
    let feedback = ["feedback"];
    let counters = a.0.path().join("primary/_system/feedback.json");
    let empty = a.json("primary", &feedback);
    assert_eq!(empty["total"], 0);
    a.json(
        "primary",
        &["recall", "AmberArchive", "--cwd", "reader", "--json"],
    );
    a.json("primary", &["search", PRIVATE, "--json"]);
    assert_eq!(a.json("primary", &feedback), empty);
    assert!(!counters.exists());
    a.cli(
        "primary",
        &["feedback", "--outcome", "useful", "--calls", "1"],
    );
    a.cli(
        "primary",
        &[
            "feedback",
            "--outcome",
            "stale",
            "--calls",
            "3",
            "--repeated",
        ],
    );
    let stats = a.json("primary", &feedback);
    for (name, count) in [
        ("total", 2),
        ("useful", 1),
        ("first_try", 1),
        ("calls", 4),
        ("stale", 1),
        ("repeated", 1),
    ] {
        assert_eq!(stats[name], count, "{stats}");
    }
    assert!(stats.as_object().unwrap().values().all(Value::is_u64));
    let persisted: Value = serde_json::from_slice(&fs::read(&counters).unwrap()).unwrap();
    assert_eq!(persisted, stats, "store only aggregate counters");
    let saved = a.snapshot();
    a.cli("primary", &["feedback", "--clear"]);
    assert_eq!(a.json("primary", &feedback), empty);
    assert!(!counters.exists());
    a.restore(&saved);
    assert_eq!(a.json("restored", &feedback), stats);
    a.json("restored", &["build", "--force", "--json"]);
    a.json(
        "restored",
        &["recall", "--intent", "memory", "--cwd", "reader", "--json"],
    );
    assert_eq!(a.json("restored", &feedback), stats);
    a.cli("restored", &["feedback", "--clear"]);
    assert_eq!(a.json("restored", &feedback), empty);
}
