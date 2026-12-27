use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::tempdir;

fn write(home: &Path, name: &str, bytes: impl AsRef<[u8]>) {
    let path = home.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn config(home: &Path, roots: &[(&str, &str)]) {
    let sources: Vec<_> = roots
        .iter()
        .map(|(agent, path)| json!({"agent":agent,"root":home.join(path)}))
        .collect();
    write(
        home,
        "config.json",
        json!({"sources_only":true,"sources":sources,"kb_root":home.join("kb")}).to_string(),
    );
}

fn cli(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_engram"));
    c.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("DSH_HOME", home.join(".dsh"))
        .args(["--config", "config.json", "--kb", "kb"]);
    c
}

fn run(home: &Path, sub: &str) -> Value {
    let out = cli(home).args([sub, "--json"]).output().unwrap();
    assert!(
        out.status.success(),
        "{sub}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn status(home: &Path) -> Value {
    let mut child = cli(home)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.as_mut().unwrap();
    for request in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"engram_status","arguments":{}}}),
    ] {
        writeln!(input, "{request}").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    let response: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(response["id"], 2);
    assert_eq!(response["result"]["isError"], false);
    serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

const ROLLOUT: &str = r#"{"type":"session_meta","payload":{"id":"main"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":"诊断日志兼容性"}}
"#;

fn frame(text: &str) -> Vec<u8> {
    zstd::encode_all(text.as_bytes(), 1).unwrap()
}

#[test]
fn probe_counts_disjoint_file_outcomes_and_sessions_separately() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    config(
        home,
        &[
            ("codex", "code"),
            ("codex", "code/day"),
            ("dsh", "sessions"),
            ("chatgpt", "web"),
        ],
    );
    write(home, "code/day/rollout-main.jsonl.zst", frame(ROLLOUT));
    write(home, "code/day/rollout-empty.jsonl", "");
    write(home, "code/day/rollout-invalid.jsonl.zst", b"invalid zstd");
    write(
        home,
        "code/day/rollout-worker.jsonl.zst",
        frame(&ROLLOUT.replace(r#""id":"main""#, r#""id":"child","source":{"subagent":{}}"#)),
    );
    let header = json!({"type":"session","version":4,"id":"dsh","createdAt":1780000000123_i64});
    let mut child = header.clone();
    child["origin"] = json!("subagent");
    write(
        home,
        "sessions/empty/session.v4.jsonl.zstd",
        frame(&format!("{header}\n")),
    );
    write(
        home,
        "sessions/worker/session.v4.jsonl.zstd",
        frame(&format!("{child}\n")),
    );
    let conversations: Vec<_> = ["first", "second"].iter().map(|id|json!({
        "id":id,"mapping":{"m":{"message":{"author":{"role":"user"},"content":{"parts":["归档测试"]}}}}
    })).collect();
    write(
        home,
        "web/conversations.json",
        json!(conversations).to_string(),
    );

    let probe = run(home, "probe");
    assert_eq!(probe["total_sessions"], 3);
    assert_eq!(probe["parse_errors"], 1);
    assert_eq!(probe["unsupported_logs"]["total"], 0);
    assert_eq!(
        probe["coverage"],
        json!({"files":7,"parsed":2,"empty":2,"subagent":2,"failed":1})
    );
    let rows = probe["sources"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for (root, parsed, empty, subagent, failed) in [
        ("code", 1, 1, 1, 1),
        ("code/day", 0, 0, 0, 0),
        ("sessions", 0, 1, 1, 0),
        ("web", 1, 0, 0, 0),
    ] {
        let row = rows
            .iter()
            .find(|r| r["root"] == json!(home.join(root)))
            .unwrap();
        let files = parsed + empty + subagent + failed;
        assert_eq!(row["files"], files);
        assert_eq!(
            row["coverage"],
            json!({"files":files,"parsed":parsed,"empty":empty,"subagent":subagent,"failed":failed})
        );
    }
    assert!(!home.join("kb").exists());
}

#[test]
fn unsupported_only_root_is_visible_without_building_an_archive() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    config(home, &[("claude", "projects")]);
    write(
        home,
        "projects/hidden-name.jsonl.zst",
        frame("unreadable by this client"),
    );
    let probe = run(home, "probe");
    assert_eq!(
        probe["unsupported_logs"],
        json!({"total":1, "by_agent":{"claude":1}})
    );
    assert_eq!(
        probe["coverage"],
        json!({"files":0,"parsed":0,"empty":0,"subagent":0,"failed":0})
    );
    assert_eq!(probe["total_sessions"], 0);
    assert_eq!(probe["parse_errors"], 0);
    assert!(probe["skipped_files"].as_array().unwrap().is_empty());
    assert!(!probe.to_string().contains("hidden-name"));
    assert!(!home.join("kb").exists());
}

#[test]
fn probe_report_and_mcp_detect_new_formats_without_names_or_duplicate_warnings() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    config(
        home,
        &[
            ("codex", "code"),
            ("workbuddy", "work"),
            ("gemini", "gem"),
            ("antigravity", "brain"),
            ("claude", "projects"),
            ("claude", "projects/inner"),
        ],
    );
    write(home, "code/rollout-main.jsonl.zst", frame(ROLLOUT));
    write(home, "work/plain.jsonl", "");
    assert_eq!(run(home, "build")["sessions_total"], 1);
    for name in [
        "projects/inner/hidden-name.jsonl.zst",
        "work/hidden-name.jsonl.gz",
        "gem/topic/chats/hidden-name.json.zstd",
        "code/rollout-hidden-name.jsonl.gz",
        "brain/hidden-name/.system_generated/logs/transcript.jsonl.zst",
        // Auxiliary files and paths outside the client's transcript layout.
        "work/hidden-name.file-rollback.ndjson",
        "work/hidden-name.acp-session.json",
        "gem/topic/other/hidden-name.json.zstd",
        "code/hidden-name.jsonl.gz",
        "brain/hidden-name/.system_generated/logs/transcript_full.jsonl.zst",
    ] {
        write(home, name, "do not parse this content");
    }
    let expected = json!({"total":5,"by_agent":{"claude":1,"workbuddy":1,"gemini":1,"codex":1,"antigravity":1}});
    let probe = run(home, "probe");
    assert_eq!(probe["parse_errors"], 0);
    assert_eq!(probe["total_sessions"], 1);
    assert_eq!(probe["coverage"]["files"], 2);
    for result in [probe, run(home, "report"), status(home)] {
        assert_eq!(result["unsupported_logs"], expected);
        assert!(!result.to_string().contains("hidden-name"));
        assert!(!result.to_string().contains("do not parse this content"));
    }
}

#[test]
fn workbuddy_auxiliary_files_do_not_replace_a_missing_primary_log() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    config(home, &[("workbuddy", "projects")]);
    for name in [
        "projects/item.acp-session.json",
        "projects/item.file-rollback.ndjson",
    ] {
        write(home, name, "not a conversation");
    }
    for total in [0, 1] {
        if total == 1 {
            write(home, "projects/item.jsonl.gz", "unsupported log");
        }
        let probe = run(home, "probe");
        assert_eq!(probe["unsupported_logs"]["total"], total);
        assert_eq!(probe["coverage"]["files"], 0);
        assert_eq!(probe["parse_errors"], 0);
        assert_eq!(probe["total_sessions"], 0);
    }
}

#[test]
fn unsupported_replacement_cannot_retire_history_even_on_force() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    config(home, &[("claude", "project")]);
    write(
        home,
        "project/worker.jsonl",
        r#"{"type":"assistant","isSidechain":true,"message":{"content":"sidechain"}}"#,
    );
    write(
        home,
        "project/a.jsonl",
        r#"{"type":"user","sessionId":"old","message":{"content":"retain this synthetic question"}}"#,
    );
    assert_eq!(run(home, "probe")["coverage"]["subagent"], 1);
    assert_eq!(run(home, "build")["sessions_total"], 1);
    fs::rename(
        home.join("project/a.jsonl"),
        home.join("project/a.jsonl.gz"),
    )
    .unwrap();
    for args in [vec!["build"], vec!["build", "--force"]] {
        let out = cli(home).args(args).output().unwrap();
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("unsupported compressed replacement"), "{err}");
        assert_eq!(run(home, "report")["sessions"], 1);
    }
}

#[test]
fn opencode_skips_the_whole_source_when_a_json_member_is_too_large() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    config(home, &[("opencode", "storage"), ("codex", "code")]);
    write(home, "code/rollout-main.jsonl", ROLLOUT);
    let messages = home.join("storage/message");
    let prompt = r#"{"role":"user","content":"preserve this prompt"}"#;
    let first = "storage/message/one/01.json";
    let second = "storage/message/one/02.json";
    write(home, first, prompt);
    write(
        home,
        second,
        r#"{"role":"assistant","content":"preserve this answer"}"#,
    );
    assert_eq!(run(home, "build")["sessions_total"], 2);

    let limit = 32 * 1024 * 1024;
    let mut large = prompt.as_bytes().to_vec();
    large.resize(limit + 1, b' ');
    write(home, second, &large);
    let out = cli(home).args(["probe", "--json"]).output().unwrap();
    let probe: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1), "{probe}");
    assert_eq!(probe["total_sessions"], 1);
    assert_eq!(probe["skipped_files"][0]["path"], json!(home.join(second)));
    assert_eq!(probe["skipped_files"][0]["limit_bytes"], limit);
    assert_eq!(probe["skipped_files"][0]["size_bytes"], limit + 1);
    assert_eq!(
        probe["explicit_roots_all_skipped"],
        json!([home.join("storage")])
    );
    assert!(engram::adapters::parse_opencode_dir(&messages).is_err());
    for args in [vec!["build"], vec!["build", "--force"]] {
        assert!(!cli(home).args(args).output().unwrap().status.success());
        let db = engram::db::Database::open_readonly(&home.join("kb")).unwrap();
        let row = db
            .load_winning_source_record("opencode:one")
            .unwrap()
            .unwrap();
        assert_eq!(row.prompts, ["preserve this prompt"]);
        assert_eq!(row.asst, ["preserve this answer"]);
    }

    // Both nested layouts and their metadata are read with the same cap.
    for name in [
        "storage/message/two/message/01.json",
        "storage/message/two/info/title.json",
        "storage/session/project/one.json",
    ] {
        let member = home.join(name);
        fs::create_dir_all(member.parent().unwrap()).unwrap();
        fs::rename(home.join(second), &member).unwrap();
        let out = cli(home).args(["probe", "--json"]).output().unwrap();
        let probe: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(probe["skipped_files"][0]["path"], json!(member));
        assert!(engram::adapters::parse_opencode_dir(&messages).is_err());
        fs::rename(member, home.join(second)).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn opencode_skips_default_directory_without_retiring_its_cached_session() {
    let tmp = tempdir().unwrap();
    let home = tmp.path();
    let run = |args: &[&str]| {
        cli(home)
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .args(args)
            .output()
            .unwrap()
    };
    write(home, "config.json", r#"{"sources_only":false}"#);
    let root = home.join(".local/share/opencode/storage/message/one/message/turns");
    write(
        &root,
        "01.json",
        r#"{"role":"user","content":"old prompt"}"#,
    );
    write(
        &root,
        "02.json",
        r#"{"role":"assistant","content":"old answer"}"#,
    );
    let initial = run(&["build", "--json"]);
    let info: Value = serde_json::from_slice(&initial.stdout).unwrap();
    assert_eq!(info["sessions_total"], 1);

    write(home, ".codex/sessions/rollout-main.jsonl", ROLLOUT);
    fs::File::create(root.join("02.json"))
        .unwrap()
        .set_len(32 * 1024 * 1024 + 1)
        .unwrap();
    let update = run(&["build", "--json"]);
    let info: Value = serde_json::from_slice(&update.stdout).unwrap();
    assert_eq!(info["sessions_total"], 2);
    assert!(info["warnings"]
        .to_string()
        .contains("skipped oversized opencode"));
    assert!(!run(&["build", "--force"]).status.success());
    let db = engram::db::Database::open_readonly(&home.join("kb")).unwrap();
    let row = db
        .load_winning_source_record("opencode:one")
        .unwrap()
        .unwrap();
    assert_eq!(row.prompts, ["old prompt"]);
    assert_eq!(row.asst, ["old answer"]);
    drop(db);

    // A recovered nested message alone must invalidate the old directory cache.
    write(
        &root,
        "02.json",
        r#"{"role":"assistant","content":"recovered answer"}"#,
    );
    assert!(run(&["build"]).status.success());
    let db = engram::db::Database::open_readonly(&home.join("kb")).unwrap();
    let row = db
        .load_winning_source_record("opencode:one")
        .unwrap()
        .unwrap();
    assert_eq!(row.asst, ["recovered answer"]);
}
