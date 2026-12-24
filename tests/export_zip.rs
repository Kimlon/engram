use engram::adapters::iter_sessions_checked;
use engram::builder::{has_unindexed_changes, run_build, BuildOptions};
use engram::config::Config;
use engram::db::Database;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

const CHAT: &str = r#"[{"id":"a","current_node":"n","mapping":{"n":{"message":{"author":{"role":"user"},"content":{"parts":["A ZIP test prompt"]}}}}}]"#;
const CLAUDE: &str = r#"[{"uuid":"web","chat_messages":[{"sender":"human","text":"give me a ZIP test result"},{"sender":"assistant","text":"keep this answer"}]}]"#;

fn pack(path: &Path, entries: &[(&str, &str)]) {
    let mut writer = ZipWriter::new(File::create(path).unwrap());
    for (name, text) in entries {
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        writer.start_file(name, options).unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
}

fn config(dir: &Path, agent: &str, source: &Path) -> Config {
    let cfg: Config = serde_json::from_value(json!({
        "kb_root":dir.join("kb"), "sources_only":true,
        "sources":[{"agent":agent,"root":source}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}
    }))
    .unwrap();
    cfg.save(Some(&dir.join("config.json"))).unwrap();
    cfg
}

fn probe(dir: &Path) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_engram"))
        .current_dir(dir)
        .args(["--config", "config.json", "probe", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn explicit_export_has_plain_json_identity_and_never_extracts_attachments() {
    for (agent, data) in [("chatgpt", CHAT), ("claude_web", CLAUDE)] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let path = root.join("export.zip");
        let plain = root.join("input.json");
        fs::write(&plain, data).unwrap();
        pack(
            &path,
            &[
                ("download/conversations.json", data),
                ("download/user.json", "invalid JSON"),
                (
                    "download/conversations-index.txt",
                    "not a conversation part",
                ),
                ("photo.jpg", "binary placeholder"),
            ],
        );
        let cfg = config(root, agent, &path);
        let expected = iter_sessions_checked(&plain, Some(agent))
            .unwrap()
            .pop()
            .unwrap();
        let report = probe(root);
        assert_eq!(report["total_sessions"], 1, "{report}");
        assert_eq!(report["parse_errors"], 0);
        let kb = root.join("kb");
        let built = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
        assert_eq!(built.sessions_total, 1);
        assert_eq!(built.files_failed, 0);
        assert!(!has_unindexed_changes(&cfg, &kb).unwrap());
        let rows = Database::open_readonly(&kb)
            .unwrap()
            .load_all_source_records()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].canonical_id, format!("{agent}:{}", expected.id));
        assert_eq!(rows[0].prompts, expected.prompts);
        assert_eq!(rows[0].asst, expected.asst);
        assert_eq!(rows[0].source_path, path.to_string_lossy());
        assert!(!root.join("download").exists() && !root.join("photo.jpg").exists());
        fs::remove_file(plain).unwrap();
        let directory = config(root, agent, root);
        assert!(directory
            .discover_sources()
            .sources
            .iter()
            .all(|s| !s.files.contains(&path)));
    }
}

#[test]
fn parts_are_ordered_and_corrupt_replacement_preserves_complete_archive() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let path = root.join("split.zip");
    let kb = root.join("kb");
    let cfg = config(root, "chatgpt", &path);
    let other = CHAT.replace(r#""id":"a""#, r#""conversation_id":"b""#);
    pack(
        &path,
        &[
            ("conversations-002.json", &other),
            ("conversations-001.json", CHAT),
        ],
    );
    let parsed = iter_sessions_checked(&path, Some("chatgpt")).unwrap();
    assert_eq!(
        parsed.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(
        run_build(&cfg, &kb, &BuildOptions::default())
            .unwrap()
            .sessions_total,
        2
    );
    let snapshot = || {
        Database::open_readonly(&kb)
            .unwrap()
            .load_all_source_records()
            .unwrap()
    };
    let before = snapshot();
    pack(
        &path,
        &[
            ("conversations-1.json", CHAT),
            ("conversations-2.json", "["),
        ],
    );
    assert_eq!(probe(root)["parse_errors"], 1);
    if let Ok(build) = run_build(&cfg, &kb, &BuildOptions::default()) {
        assert_eq!(build.files_failed, 1);
    }
    assert_eq!(snapshot(), before);
    assert!(has_unindexed_changes(&cfg, &kb).unwrap());
    // A missing last volume cannot be detected by sequence numbers alone.
    pack(&path, &[("conversations-001.json", CHAT)]);
    for force in [false, true] {
        let error = run_build(
            &cfg,
            &kb,
            &BuildOptions {
                force,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("ZIP export lost"), "{error}");
        assert_eq!(snapshot(), before);
    }
}

#[test]
fn ignored_export_fields_still_supply_redaction_context() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let path = root.join("chat.zip");
    let kb = root.join("kb");
    let cfg = config(root, "chatgpt", &path);
    let raw = CHAT
        .replace("A ZIP test prompt", "a test with MockContext74!")
        .replace(
            r#""id":"a""#,
            r#""id":"a","unused":"pass\u0077ord=MockContext74!""#,
        );
    pack(&path, &[("conversations.json", &raw)]);
    assert_eq!(
        run_build(&cfg, &kb, &BuildOptions::default())
            .unwrap()
            .sessions_total,
        1
    );
    let rows = Database::open_readonly(&kb)
        .unwrap()
        .load_all_source_records()
        .unwrap();
    assert!(rows[0].prompts[0].contains("a test with"));
    assert!(!rows[0].prompts[0].contains("MockContext74"));
}

#[test]
fn rejects_ambiguous_incomplete_unsafe_and_wrong_format_exports() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("bad.zip");
    let single = "conversations.json";
    let part = "conversations-1.json";
    for entries in [
        vec![("account.json", CHAT)],
        vec![("../conversations.json", CHAT)],
        vec![(single, CLAUDE)],
        vec![(single, r#"[{"mapping":{}}]"#)],
        vec![(single, r#"[{"mapping":{},"id":"  "}]"#)],
        vec![(single, CHAT), (part, CHAT)],
        vec![
            ("a/conversations.json", CHAT),
            ("b/conversations.json", CHAT),
        ],
        vec![(part, CHAT), ("conversations-2.json", CHAT)],
        vec![(part, CHAT), ("conversations-3.json", "[]")],
        vec![("conversations-01.json", CHAT), (part, "[]")],
    ] {
        pack(&path, &entries);
        assert!(
            iter_sessions_checked(&path, Some("chatgpt")).is_err(),
            "{entries:?}"
        );
    }
    pack(&path, &[(single, "[]")]);
    assert!(iter_sessions_checked(&path, Some("chatgpt"))
        .unwrap()
        .is_empty());
    fs::write(&path, b"broken ZIP").unwrap();
    assert!(iter_sessions_checked(&path, Some("chatgpt")).is_err());
}

#[test]
fn size_limit_applies_after_decompression() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("large.zip");
    let oversized = format!("{CHAT}{}", " ".repeat(32 * 1024 * 1024));
    pack(&path, &[("conversations.json", &oversized)]);
    assert!(path.metadata().unwrap().len() < 1024 * 1024);
    assert!(iter_sessions_checked(&path, Some("chatgpt")).is_err());
}

#[test]
fn archive_errors_do_not_echo_attachment_names_or_conversation_text() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("bad.zip");
    let mut writer = ZipWriter::new(File::create(&path).unwrap());
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, value) in [
        ("conversations.json", CHAT),
        ("private-name.txt", "private body"),
    ] {
        writer.start_file(name, stored).unwrap();
        writer.write_all(value.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    let original = fs::read(&path).unwrap();
    // Corrupt only the local attachment name or the stored conversation CRC.
    // The latter still decodes as valid JSON, and must not be accepted.
    for needle in ["private-name.txt", "A ZIP test prompt"] {
        let mut changed = original.clone();
        let start = changed
            .windows(needle.len())
            .position(|p| p == needle.as_bytes())
            .unwrap();
        changed[start] = b'X';
        fs::write(&path, changed).unwrap();
        let error = iter_sessions_checked(&path, Some("chatgpt")).unwrap_err();
        let message = format!("{error:#}");
        for private in ["rivate-name", "private body", "ZIP test prompt"] {
            assert!(!message.contains(private));
        }
    }
}
