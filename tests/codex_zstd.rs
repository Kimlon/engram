use engram::adapters::{iter_sessions_with_outcome, ParseOutcome};
use engram::builder::{has_unindexed_changes, run_build, BuildOptions};
use engram::config::Config;
use engram::db::{Database, SourceRecordRow};
use engram::mcp::handle_rpc_checked;
use engram::model::BuildSummary;
use serde_json::{json, Value};
use std::{fs, io::Write, path::Path, process::Command};
use tempfile::TempDir;

const PLAIN: &str = "rollout-main.jsonl";
const PACKED: &str = "rollout-main.jsonl.zst";
const LOG: &str = r#"{"type":"session_meta","timestamp":1765000000,"payload":{"id":"main","cwd":"/work/beacon"}}
{"type":"response_item","timestamp":1765000001,"payload":{"type":"message","role":"user","content":"核对缓存策略。"}}
{"type":"response_item","timestamp":1765000002,"payload":{"type":"message","role":"assistant","phase":"final_answer","content":"最终决定，AtlasBeacon 使用分段缓存。"}}
"#;
const TAIL: &str = r#"{"type":"response_item","timestamp":1765000003,"payload":{"type":"message","role":"user","content":"继续检查第二段。"}}
"#;

fn frame(text: &str) -> Vec<u8> {
    zstd::encode_all(text.as_bytes(), 1).unwrap()
}

struct Archive {
    dir: TempDir,
    cfg: Config,
}

impl Archive {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("sessions");
        fs::create_dir(&src).unwrap();
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":dir.path().join("kb"), "sources_only":true,
            "sources":[{"agent":"codex","root":src}],
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}
        }))
        .unwrap();
        cfg.save(Some(&dir.path().join("config.json"))).unwrap();
        Self { dir, cfg }
    }

    fn root(&self) -> &Path {
        Path::new(&self.cfg.kb_root)
    }

    fn write(&self, name: &str, data: impl AsRef<[u8]>) {
        fs::write(self.dir.path().join("sessions").join(name), data).unwrap();
    }

    fn build(&self) -> BuildSummary {
        let s = run_build(&self.cfg, self.root(), &BuildOptions::default()).unwrap();
        assert_eq!(s.files_failed, 0, "{:?}", s.warnings);
        assert_eq!(s.sessions_total, 1);
        s
    }

    fn record(&self) -> SourceRecordRow {
        let db = Database::open_readonly(self.root()).unwrap();
        assert_eq!(db.count_sessions().unwrap(), 1);
        let mut rows = db.load_all_source_records().unwrap();
        assert_eq!(rows.len(), 1);
        rows.pop().unwrap()
    }

    fn assert_rejected(&self, old: &SourceRecordRow) {
        assert!(has_unindexed_changes(&self.cfg, self.root()).unwrap());
        if let Ok(s) = run_build(&self.cfg, self.root(), &BuildOptions::default()) {
            assert_eq!(s.files_failed, 1, "{:?}", s.warnings);
            assert_eq!(s.sessions_deleted, 0);
        }
        assert_eq!(self.record(), *old);
        assert!(has_unindexed_changes(&self.cfg, self.root()).unwrap());
    }

    fn cli(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.dir.path())
            .args(["--config", "config.json"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}

#[test]
fn plain_append_then_compression_keeps_exact_turns_and_cached_reads() {
    let a = Archive::new();
    a.write(PLAIN, LOG);
    a.build();
    let plain = a.dir.path().join("sessions").join(PLAIN);
    fs::OpenOptions::new()
        .append(true)
        .open(&plain)
        .unwrap()
        .write_all(TAIL.as_bytes())
        .unwrap();
    assert_eq!(a.build().files_appended, 1);
    let mut before = a.record();
    assert_eq!(before.msgs, 3);
    // Concatenated frames must reconstruct both the old prefix and the tail.
    a.write(PACKED, [frame(LOG), frame(TAIL)].concat());
    fs::remove_file(&plain).unwrap();
    assert!(has_unindexed_changes(&a.cfg, a.root()).unwrap());
    let s = a.build();
    assert_eq!(
        (s.files_appended, s.files_parsed, s.sessions_deleted),
        (0, 1, 0)
    );
    let after = a.record();
    assert!(after.source_path.ends_with(PACKED));
    before.source_path = after.source_path.clone();
    assert_eq!(after, before);
    assert!(!plain.exists());
    assert!(!has_unindexed_changes(&a.cfg, a.root()).unwrap());
    let cached = a.build();
    assert_eq!((cached.files_skipped_cached, cached.files_parsed), (1, 0));
    a.write(PACKED, frame(&LOG.replace("分段缓存", "第二版缓存方案")));
    let refresh = a.build();
    assert_eq!((refresh.files_appended, refresh.jsonl_bytes_reused), (0, 0));
    assert!(a.record().asst[0].contains("第二版缓存方案"));
}

#[test]
fn live_log_wins_over_same_name_archive_without_duplicate_indexing() {
    let a = Archive::new();
    a.write(PLAIN, LOG);
    a.write(PACKED, frame(&format!("{LOG}{TAIL}")));
    assert_eq!(a.build().files_total, 1);
    let current = a.record();
    assert!(current.source_path.ends_with(PLAIN));
    assert_eq!(current.msgs, 2);
    fs::remove_file(a.dir.path().join("sessions").join(PLAIN)).unwrap();
    assert_eq!(a.build().files_total, 1);
    assert_eq!(a.record().msgs, 3);
    // A longer packed record must not linger when the live file reappears.
    a.write(PLAIN, LOG);
    assert_eq!(a.build().files_total, 1);
    assert_eq!(a.record(), current);
    assert!(!has_unindexed_changes(&a.cfg, a.root()).unwrap());
}

#[test]
fn invalid_replacement_preserves_plain_record_until_a_complete_frame_arrives() {
    let a = Archive::new();
    a.write(PLAIN, LOG);
    a.build();
    let before = a.record();
    fs::remove_file(a.dir.path().join("sessions").join(PLAIN)).unwrap();
    let mut truncated = frame(LOG);
    truncated.pop();
    for bytes in [
        b"not zstd".to_vec(),
        truncated,
        frame(&LOG.replace("\"main\"", "\"other\"")),
    ] {
        a.write(PACKED, bytes);
        a.assert_rejected(&before);
    }
    a.write(PACKED, frame(LOG));
    a.build();
    assert!(a.record().source_path.ends_with(PACKED));
}

#[test]
fn failed_recompression_and_oversize_decoded_line_preserve_previous_evidence() {
    let a = Archive::new();
    a.write(PACKED, frame(LOG));
    a.build();
    let before = a.record();
    let mut corrupt = frame(&LOG.replace("AtlasBeacon", "partial"));
    corrupt.extend_from_slice(b"broken trailing frame");
    a.write(PACKED, corrupt);
    a.assert_rejected(&before);
    // Packed logs must not replace history with a partial parse, even
    // when a damaged tool record follows perfectly valid dialogue.
    let mixed = format!("{LOG}{{bad tool output}}\n");
    a.write(PACKED, frame(&mixed));
    a.assert_rejected(&before);
    let probe: serde_json::Value = serde_json::from_str(&a.cli(&["probe", "--json"])).unwrap();
    assert_eq!(probe["coverage"]["failed"], 1);
    assert_eq!(probe["total_sessions"], 0);
    a.write(PLAIN, &mixed);
    let probe: serde_json::Value = serde_json::from_str(&a.cli(&["probe", "--json"])).unwrap();
    assert_eq!(probe["coverage"]["parsed"], 1);
    assert_eq!(probe["total_sessions"], 1);
    fs::remove_file(a.dir.path().join("sessions").join(PLAIN)).unwrap();
    // Valid JSON. Only the decoded line length should disqualify it.
    let huge = format!("{LOG}{{}}{}\n", " ".repeat(4 * 1024 * 1024 - 2));
    a.write(PACKED, frame(&huge));
    a.assert_rejected(&before);
}

#[test]
fn compressed_subagent_excludes_only_own_thread() {
    let a = Archive::new();
    let child = LOG.replace(
        r#""id":"main""#,
        r#""id":"child","session_id":"main","parent_thread_id":"main","source":{"subagent":{}}"#,
    );
    let name = "rollout-child.jsonl.zst";
    a.write(name, frame(&child));
    a.write(PACKED, frame(LOG));
    let path = a.dir.path().join("sessions").join(name);
    let parsed = iter_sessions_with_outcome(&path, Some("codex")).unwrap();
    assert!(matches!(parsed, ParseOutcome::Excluded(ids) if ids == ["codex:child"]));
    assert_eq!(a.build().files_total, 2);
    assert_eq!(a.record().canonical_id, "codex:main");
}

#[test]
fn cli_search_reference_opens_same_quote_in_cli_and_mcp() {
    let a = Archive::new();
    a.write(PACKED, frame(LOG));
    a.build();
    let search: Value =
        serde_json::from_str(&a.cli(&["search", "AtlasBeacon", "--cwd", "/work/beacon", "--json"]))
            .unwrap();
    let hit = &search["hits"][0];
    assert_eq!(hit["canonical_id"], "codex:main");
    let reference = hit["reference"].as_str().unwrap();
    let cli = a.cli(&[
        "show",
        "codex:main",
        "--at",
        reference,
        "--max-tokens",
        "300",
    ]);
    let mcp = handle_rpc_checked(
        &a.cfg,
        a.root(),
        "tools/call",
        &json!({
            "name":"engram_show",
            "arguments":{"session_id":"codex:main","at":reference,"max_tokens":300}
        }),
    )
    .unwrap();
    assert_eq!(mcp["isError"], false);
    assert!(cli.contains("AtlasBeacon 使用分段缓存"));
    assert_eq!(
        cli.trim_end(),
        mcp["content"][0]["text"].as_str().unwrap().trim_end()
    );
}

#[test]
fn archive_opt_in_is_shared_by_probe_build_and_explicit_only_mode() {
    let a = Archive::new();
    let home = a.dir.path();
    let archived = home.join(".codex/archived_sessions");
    let active = home.join(".codex/sessions");
    fs::create_dir_all(&archived).unwrap();
    fs::create_dir_all(&active).unwrap();
    fs::write(active.join(PACKED), frame(LOG)).unwrap();
    fs::write(
        archived.join("rollout-old.jsonl.zst"),
        frame(&LOG.replace("main", "archived")),
    )
    .unwrap();
    let run = |cfg: Value, sub: &str| -> Value {
        fs::write(home.join("config.json"), cfg.to_string()).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(home)
            .env("HOME", home)
            .env("DSH_HOME", home.join(".dsh"))
            .args(["--config", "config.json", "--kb", "kb", sub, "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let status_roots = || {
        use std::process::Stdio;
        let mut mcp = Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(home)
            .env("HOME", home)
            .env("DSH_HOME", home.join(".dsh"))
            .args(["--config", "config.json", "--kb", "kb", "mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = mcp.stdin.as_mut().unwrap();
        for req in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"engram_status","arguments":{}}}),
        ] {
            writeln!(input, "{req}").unwrap();
        }
        let out = mcp.wait_with_output().unwrap();
        assert!(out.status.success());
        let resp: Value = serde_json::from_str(
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .last()
                .unwrap(),
        )
        .unwrap();
        let status: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        status["sources"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["agent"] == "codex")
            .count()
    };
    assert_eq!(run(json!({}), "probe")["total_sessions"], 1);
    assert_eq!(status_roots(), 1);
    let both = json!({"codex_archived_sessions":true});
    assert_eq!(run(both.clone(), "probe")["total_sessions"], 2);
    assert_eq!(run(both, "build")["sessions_total"], 2);
    assert_eq!(status_roots(), 2);
    assert_eq!(
        run(
            json!({"sources_only":true,"codex_archived_sessions":true}),
            "probe"
        )["total_sessions"],
        0
    );
    assert_eq!(
        run(
            json!({"sources_only":true,"sources":[{"agent":"codex","root":archived}]}),
            "probe"
        )["total_sessions"],
        1
    );
}

#[test]
fn compressed_tool_event_redacts_bare_values_across_cached_sources() {
    for output in [
        r#""password=MockContext74!""#,
        r#""pass\u0077ord=MockContext74!""#,
        r#"{"pass\u0077ord":"MockContext74!"}"#,
        r#""accessKey=MockContext74!""#,
        r#""\u0061ccessKey=MockContext74!""#,
        r#""privateKey=MockContext74!""#,
        r#""password:\r\nMockContext74!""#,
    ] {
        let a = Archive::new();
        let bare = LOG.replace("AtlasBeacon", "MockContext74!");
        a.write(PLAIN, bare);
        a.build();
        assert!(a.record().asst[0].contains("MockContext74!"));
        // The tool result is intentionally absent from the extracted dialogue.
        let event =
            r#"{"type":"response_item","payload":{"type":"function_call_output","output":OUTPUT}}"#
                .replace("OUTPUT", output);
        a.write(
            "rollout-tool.jsonl.zst",
            frame(&format!("{}\n{event}\n", LOG.replace("main", "tool"))),
        );
        let report = run_build(&a.cfg, a.root(), &BuildOptions::default()).unwrap();
        assert_eq!(report.files_failed, 0);
        assert_eq!(report.sessions_total, 2);
        let check = || {
            let db = Database::open_readonly(a.root()).unwrap();
            let rec = db
                .get_session_by_id_or_prefix("codex:main")
                .unwrap()
                .unwrap();
            let raw = fs::read_to_string(a.root().join(rec.raw_md_path)).unwrap();
            assert!(!raw.contains("MockContext74"));
            assert!(db
                .load_all_source_records()
                .unwrap()
                .iter()
                .all(|s| !s.asst.join("").contains("MockContext74")));
        };
        check();
        a.write(
            PLAIN,
            format!("{}{TAIL}", LOG.replace("AtlasBeacon", "MockContext74!")),
        );
        let next = run_build(&a.cfg, a.root(), &BuildOptions::default()).unwrap();
        assert_eq!(next.files_failed, 0);
        check();
    }
}

#[test]
fn workspace_review_checks_the_owner_of_a_packed_log() {
    let a = Archive::new();
    let history = LOG.replace(r#""cwd":"/work/beacon""#, r#""source":"cli""#);
    let turn = r#"{"type":"turn_context","payload":{"cwd":"/work/beacon"}}"#;
    a.write(PACKED, frame(&format!("{history}{turn}\n")));
    a.build();
    let review = engram::bindings::review(a.root(), None).unwrap();
    assert_eq!(review.sessions.len(), 1);
    assert_eq!(review.sessions[0].cwd.as_deref(), Some("/work/beacon"));
    a.write(PACKED, frame(&history.replace("main", "other")));
    assert_eq!(
        engram::bindings::review(a.root(), None).unwrap().sessions[0].status,
        "unavailable"
    );
}

#[test]
fn oversized_image_in_tool_keeps_surrounding_text_and_later_turns() {
    let a = Archive::new();
    let image = "A".repeat(3 * 1024 * 1024);
    let tool = json!({"type":"response_item","payload":{"type":"custom_tool_call_output","output":[
        {"image_url":format!("data:image/png;base64,{image}")},
        {"image_url":format!("data:image/jpeg;base64,{image}")},
        {"text":"password=MockContext74!"}
    ]}});
    let log = LOG.replace("AtlasBeacon", "MockContext74!");
    a.write(PACKED, frame(&format!("{log}{tool}\n{TAIL}")));
    a.build();
    let before = a.record();
    assert_eq!(before.msgs, 3);
    assert!(!before.asst[0].contains("MockContext74"));
    let too_long = json!({"type":"compacted","payload":{
        "image_url":format!("data:image/png;base64,{image}"),
        "text":"T".repeat(4*1024*1024)
    }});
    a.write(PACKED, frame(&format!("{LOG}{too_long}\n")));
    a.assert_rejected(&before);
    a.write(
        PACKED,
        frame(&format!(
            "{LOG}{{\"image_url\":\"data:image/png;base64,{image}{image}!bad\"}}\n"
        )),
    );
    a.assert_rejected(&before);
}

#[test]
fn decoded_limit_counts_all_frames() {
    let a = Archive::new();
    let block = frame(&format!("{{}}{}\n", " ".repeat(1024 * 1024 - 3)));
    a.write(PACKED, [frame(LOG), block.repeat(256)].concat());
    let path = a.dir.path().join("sessions").join(PACKED);
    let err = iter_sessions_with_outcome(&path, Some("codex"))
        .err()
        .unwrap();
    assert!(err.to_string().contains("268435456"), "{err}");
}

#[test]
fn packed_rewrite_with_another_id_is_not_a_valid_replacement() {
    let a = Archive::new();
    a.write(PACKED, frame(LOG));
    a.build();
    let before = a.record();
    a.write(PACKED, frame(&LOG.replace("main", "other")));
    a.assert_rejected(&before);
}

#[test]
fn oversized_packed_sibling_cannot_retire_a_cached_log() {
    let a = Archive::new();
    a.write(PLAIN, LOG);
    a.build();
    let before = a.record();
    let dir = a.dir.path().join("sessions");
    fs::remove_file(dir.join(PLAIN)).unwrap();
    fs::File::create(dir.join(PACKED))
        .unwrap()
        .set_len(256 * 1024 * 1024 + 1)
        .unwrap();
    a.write("rollout-extra.jsonl", LOG.replace("main", "another"));
    a.assert_rejected(&before);
}

#[test]
fn oversized_plain_log_still_shadows_a_stale_compressed_copy() {
    let a = Archive::new();
    a.write(PACKED, frame(LOG));
    fs::File::create(a.dir.path().join("sessions").join(PLAIN))
        .unwrap()
        .set_len(256 * 1024 * 1024 + 1)
        .unwrap();
    let inventory = a.cfg.discover_sources();
    assert_eq!(inventory.skipped_files.len(), 1);
    assert!(inventory.sources.is_empty());
    assert_eq!(inventory.explicit_roots_all_skipped.len(), 1);
}

#[test]
fn compressed_child_replacement_must_preserve_the_excluded_thread() {
    let a = Archive::new();
    let child = LOG.replace(r#""id":"main""#, r#""id":"child","source":{"subagent":{}}"#);
    a.write("rollout-parent.jsonl", LOG);
    a.write(PLAIN, &child);
    a.build();
    fs::remove_file(a.dir.path().join("sessions").join(PLAIN)).unwrap();
    a.write(PACKED, frame(&child.replace("child", "another")));
    let before = a.record();
    a.assert_rejected(&before);
    a.write(PACKED, frame(&child));
    a.build();
    assert_eq!(a.record(), before);
    assert!(!has_unindexed_changes(&a.cfg, a.root()).unwrap());
}

#[test]
fn image_prefix_split_after_an_earlier_image_keeps_the_following_turn() {
    let a = Archive::new();
    let prefix = r#"{"type":"compacted","payload":[{"image_url":"data:image/png;base64,"#;
    let second = r#""},{"image_url":"data:image/png;base64,"#;
    for padding in [
        4 * 1024 * 1024 - prefix.len() - 12,
        4 * 1024 * 1024 + 1 - prefix.len() - second.len(),
    ] {
        let body = format!(r#"{prefix}{}{second}AAAA"}}]}}"#, "A".repeat(padding));
        a.write(PACKED, frame(&format!("{LOG}{body}\n{TAIL}")));
        a.build();
        assert_eq!(a.record().msgs, 3);
    }
}

#[test]
fn decoded_limit_counts_skipped_image_bytes() {
    let a = Archive::new();
    let block = frame(&"A".repeat(1024 * 1024));
    let start = frame(&format!(r#"{LOG}{{"image_url":"data:image/png;base64,"#));
    a.write(PACKED, [start, block.repeat(256), frame(r#""}"#)].concat());
    let path = a.dir.path().join("sessions").join(PACKED);
    let err = iter_sessions_with_outcome(&path, Some("codex"))
        .err()
        .unwrap();
    assert!(err.to_string().contains("268435456"), "{err}");
}

#[test]
fn cached_packed_messages_are_scrubbed_after_rule_changes_and_json_decoding() {
    let a = Archive::new();
    a.write(PACKED, frame(&LOG.replace("AtlasBeacon", "MockContext74!")));
    a.build();
    assert!(a.record().asst[0].contains("MockContext74!"));
    let db = rusqlite::Connection::open(a.root().join("_system/engram.db")).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE meta SET value='previous' WHERE key='redact_rules_version'",
            []
        )
        .unwrap(),
        1
    );
    drop(db);
    let secret = LOG
        .replace("main", "context")
        .replace("AtlasBeacon", r#"pass\u0077ord=MockContext74!"#);
    a.write("rollout-context.jsonl.zst", frame(&secret));
    let check = || {
        let report = run_build(&a.cfg, a.root(), &BuildOptions::default()).unwrap();
        assert_eq!(report.files_failed, 0);
        assert_eq!(report.sessions_total, 2);
        assert_eq!(report.files_skipped_cached, 1);
        let db = Database::open_readonly(a.root()).unwrap();
        let rows = db.load_all_source_records().unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert!(!row.asst.join("").contains("MockContext74"));
        }
        let rec = db
            .get_session_by_id_or_prefix("codex:main")
            .unwrap()
            .unwrap();
        assert!(!fs::read_to_string(a.root().join(rec.raw_md_path))
            .unwrap()
            .contains("MockContext74"));
    };
    check();
    // Only the source providing context is cached on the next pass.
    a.write(
        PACKED,
        frame(&format!("{LOG}{TAIL}").replace("AtlasBeacon", "MockContext74!")),
    );
    check();
}

#[test]
fn codex_state_excludes_a_child_even_with_a_packed_conversation() {
    let a = Archive::new();
    let dir = a.dir.path().join("sessions");
    let history = dir.join("thread_history_1.sqlite");
    let state = dir.join("state_8.sqlite");
    rusqlite::Connection::open(&history).unwrap().execute_batch(r#"
        CREATE TABLE thread_items(thread_id TEXT, item_type TEXT, created_at_ms INTEGER,rollout_ordinal INTEGER, item_json TEXT);
        INSERT INTO thread_items VALUES('child','userMessage',1794500000000,1,'{"content":"child prompt"}');
    "#).unwrap();
    rusqlite::Connection::open(&state)
        .unwrap()
        .execute_batch(
            r#"
        CREATE TABLE threads(id TEXT PRIMARY KEY,cwd TEXT,source TEXT);
        INSERT INTO threads VALUES('child','/repo','{"subagent":"worker"}');
    "#,
        )
        .unwrap();
    let mut cfg = a.cfg.clone();
    cfg.sources.push(engram::config::SourceConfig {
        agent: "codex".into(),
        root: history.to_string_lossy().into_owned(),
    });
    a.write(PACKED, frame(LOG));
    a.write(
        "rollout-child.jsonl.zst",
        frame(&LOG.replace("main", "child")),
    );
    let report = run_build(&cfg, a.root(), &BuildOptions::default()).unwrap();
    assert_eq!(report.files_failed, 0);
    assert_eq!(report.files_total, 3);
    let db = Database::open_readonly(a.root()).unwrap();
    assert_eq!(
        db.load_all_canonical_ids_in_sessions().unwrap(),
        ["codex:main"]
    );
}

#[test]
fn oversized_non_image_prefix_is_not_exempt_at_the_image_boundary() {
    let a = Archive::new();
    let prefix = r#"{"type":"compacted","padding":""#;
    let image = r#"","image_url":"data:image/png;base64,"#;
    let padding = 4 * 1024 * 1024 + 1 - prefix.len() - image.len();
    let line = format!(r#"{prefix}{}{image}AAAA"}}"#, "X".repeat(padding));
    a.write(PACKED, frame(&format!("{LOG}{line}\n{TAIL}")));
    let path = a.dir.path().join("sessions").join(PACKED);
    let error = iter_sessions_with_outcome(&path, Some("codex")).unwrap_err();
    assert!(error.to_string().contains("line exceeds"), "{error}");
}
