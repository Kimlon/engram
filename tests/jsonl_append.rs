use engram::builder::{run_build, run_lint, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::{Database, SourceRecordRow};
use engram::model::{BuildSummary, SearchHit, Turn};
use engram::recall::{run_search, show_session_configured, SearchOptions};
use std::{fs, io::Write, path::Path};
use tempfile::TempDir;

const PREFIX: &str = r#"{"type":"session_meta","timestamp":1765000000,"payload":{"session_id":"main","cwd":"/repo/demo"}}
{"type":"response_item","timestamp":1765000001,"payload":{"type":"message","role":"user","content":"请检查队列"}}
{"type":"response_item","timestamp":1765000002,"payload":{"type":"message","role":"assistant","phase":"final_answer","content":"保存 oldmarker 作为起点。"}}
"#;
const EVENT: &str = r#"{"type":"event_msg","timestamp":1765000003,"payload":{"type":"user_message","message":"再看下游"}}
"#;
const TAIL: &str = r#"{"type":"response_item","timestamp":1765000004,"payload":{"type":"message","role":"user","content":"再看下游"}}
{"type":"response_item","timestamp":1765000005,"payload":{"type":"message","role":"assistant","phase":"commentary","content":"正在排查。"}}
{"type":"response_item","timestamp":1765000006,"payload":{"type":"message","role":"assistant","phase":"final_answer","content":"结论：下游改用 tailmarker。"}}
"#;

fn setup(dir: &Path, prefix: &str) -> Config {
    let src = dir.join("sessions");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("rollout-main.jsonl"), prefix).unwrap();
    Config {
        kb_root: dir.join("kb").to_string_lossy().into_owned(),
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: src.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    }
}

fn append(dir: &Path, suffix: &str) {
    fs::OpenOptions::new()
        .append(true)
        .open(dir.join("sessions/rollout-main.jsonl"))
        .unwrap()
        .write_all(suffix.as_bytes())
        .unwrap();
}

fn build(cfg: &Config) -> BuildSummary {
    let summary = run_build(
        cfg,
        Path::new(&cfg.kb_root),
        &BuildOptions {
            quiet: true,
            ..BuildOptions::default()
        },
    )
    .unwrap();
    assert_eq!(summary.files_failed, 0, "{:?}", summary.warnings);
    summary
}

fn only_record(cfg: &Config) -> SourceRecordRow {
    let db = Database::open_readonly(Path::new(&cfg.kb_root)).unwrap();
    let mut records = db.load_all_source_records().unwrap();
    assert_eq!(records.len(), 1);
    records.pop().unwrap()
}

fn search(cfg: &Config, query: &str) -> Vec<SearchHit> {
    run_search(
        cfg,
        Path::new(&cfg.kb_root),
        &SearchOptions {
            query: query.into(),
            force_gate: true,
            ..SearchOptions::default()
        },
    )
    .unwrap()
    .0
}

#[test]
fn append_preserves_turns_and_matches_fresh_archive() {
    let dir = TempDir::new().unwrap();
    let cfg = setup(dir.path(), PREFIX);
    assert_eq!(build(&cfg).files_appended, 0);
    append(dir.path(), &format!("{EVENT}{TAIL}"));
    let summary = build(&cfg);
    assert_eq!(summary.files_skipped_cached, 0);
    assert_eq!(summary.files_appended, 1);
    assert_eq!(summary.jsonl_bytes_reused, PREFIX.len() as u64);
    assert_eq!(summary.sessions_total, 1);

    let fresh = Config {
        kb_root: dir.path().join("fresh").to_string_lossy().into_owned(),
        ..cfg.clone()
    };
    assert_eq!(build(&fresh).files_appended, 0);
    let actual = only_record(&cfg);
    let expected = only_record(&fresh);
    assert_eq!(actual.prompts, expected.prompts);
    assert_eq!(actual.asst, expected.asst);
    assert_eq!(actual.timeline, expected.timeline);
    assert_eq!(actual.msgs, 5);
    assert_eq!(actual.raw_chars, expected.raw_chars);
    assert_eq!((actual.start, actual.end), (expected.start, expected.end));
    assert_eq!(
        actual.timeline,
        [
            Turn::prompt(0, Some(1765000001.0)),
            Turn::assistant(0, Some(1765000002.0)).with_phase(Some("final_answer")),
            Turn::prompt(1, Some(1765000003.0)),
            Turn::assistant(1, Some(1765000005.0)).with_phase(Some("commentary")),
            Turn::assistant(2, Some(1765000006.0)).with_phase(Some("final_answer")),
        ]
    );
    let timeline = |cfg: &Config| {
        show_session_configured(
            cfg,
            Path::new(&cfg.kb_root),
            "codex:main",
            "timeline",
            None,
            1200,
        )
        .unwrap()
        .unwrap()
    };
    assert_eq!(timeline(&cfg), timeline(&fresh));
    for marker in ["oldmarker", "tailmarker"] {
        let hits = search(&cfg, marker);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].canonical_id, "codex:main");
        assert!(hits[0].snippet.contains(marker));
    }
    let unchanged = build(&cfg);
    assert_eq!(unchanged.files_skipped_cached, 1);
    assert_eq!(unchanged.files_appended, 0);
    assert_eq!(unchanged.jsonl_bytes_reused, 0);
}

#[test]
fn equal_length_prefix_edit_before_append_forces_full_parse() {
    let dir = TempDir::new().unwrap();
    let cfg = setup(dir.path(), PREFIX);
    build(&cfg);
    let edited = PREFIX.replace("oldmarker", "newmarker");
    assert_eq!(edited.len(), PREFIX.len());
    fs::write(dir.path().join("sessions/rollout-main.jsonl"), edited).unwrap();
    append(dir.path(), TAIL);
    let summary = build(&cfg);
    assert_eq!(summary.files_appended, 0);
    assert_eq!(summary.jsonl_bytes_reused, 0);
    assert_eq!(summary.files_parsed, 1);
    assert!(search(&cfg, "oldmarker").is_empty());
    assert_eq!(search(&cfg, "newmarker").len(), 1);
    assert_eq!(search(&cfg, "tailmarker").len(), 1);
}

#[test]
fn unsafe_boundaries_do_not_resume_or_duplicate_prompts() {
    for (case, prefix, separator) in [
        ("missing newline", PREFIX.trim_end().to_owned(), "\n"),
        ("pending user event", format!("{PREFIX}{EVENT}"), ""),
        (
            "missing metadata",
            PREFIX.split_once('\n').unwrap().1.to_owned(),
            "",
        ),
        (
            "missing timestamps",
            PREFIX
                .replace("\"timestamp\":1765000000,", "")
                .replace("\"timestamp\":1765000001,", "")
                .replace("\"timestamp\":1765000002,", ""),
            "",
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let cfg = setup(dir.path(), &prefix);
        assert_eq!(build(&cfg).sessions_total, 1, "{case}");
        append(dir.path(), &format!("{separator}{TAIL}"));
        let summary = build(&cfg);
        assert_eq!(summary.files_parsed, 1, "{case}");
        assert_eq!(summary.files_appended, 0, "{case}");
        assert_eq!(summary.jsonl_bytes_reused, 0, "{case}");
        let rec = only_record(&cfg);
        assert_eq!(rec.prompts, ["请检查队列", "再看下游"], "{case}");
        assert_eq!(rec.asst.len(), 3, "{case}");
        assert!(rec.asst[2].contains("tailmarker"), "{case}");
    }
}

#[test]
fn appended_secret_context_protects_both_prefix_and_unchanged_files() {
    let dir = TempDir::new().unwrap();
    let prefix = PREFIX.replace("oldmarker", "CrossBatch99!");
    let cfg = setup(dir.path(), &prefix);
    let other = prefix
        .replace("main", "other")
        .replace("请检查队列", "配置 password=EarlierValue88!");
    fs::write(dir.path().join("sessions/rollout-other.jsonl"), other).unwrap();
    assert_eq!(build(&cfg).sessions_total, 2);
    assert_eq!(search(&cfg, "CrossBatch99").len(), 2);

    // The new context must also scrub cached text. Conversely an old context
    // in the unchanged file must cover a newly appended bare value.
    append(
        dir.path(),
        &TAIL.replace("tailmarker", "EarlierValue88! 和 password=CrossBatch99!"),
    );
    let summary = build(&cfg);
    assert_eq!(summary.files_appended, 1);
    assert_eq!(summary.jsonl_bytes_reused, prefix.len() as u64);
    assert_eq!(summary.files_skipped_cached, 1);
    let kb = Path::new(&cfg.kb_root);
    let db = Database::open_readonly(kb).unwrap();
    let records = db.load_all_source_records().unwrap();
    assert_eq!(records.len(), 2);
    for term in ["CrossBatch99", "EarlierValue88"] {
        assert!(search(&cfg, term).is_empty());
        for rec in &records {
            assert!(!rec.prompts.join("\n").contains(term));
            assert!(!rec.asst.join("\n").contains(term));
            let session = db
                .get_session_by_id_or_prefix(&rec.canonical_id)
                .unwrap()
                .unwrap();
            let raw = fs::read_to_string(kb.join(session.raw_md_path)).unwrap();
            assert!(!raw.contains(term));
        }
    }
    let report = run_lint(kb).unwrap();
    assert_eq!(report.leak_count, 0, "{:?}", report.issues);
    assert_eq!(report.io_errors, 0);
}

fn padded_prefix() -> String {
    let pad = "x".repeat(70_000);
    format!("{PREFIX}{{\"type\":\"note\",\"padding\":\"{pad}\"}}\n{{\"type\":\"note\",\"password\":\"EarlierValue88!\"}}\n")
}

#[test]
fn verified_replay_restores_context_and_discovers_secrets_on_both_sides() {
    let dir = TempDir::new().unwrap();
    let prefix = padded_prefix().replace("oldmarker", "CrossBatch99!");
    let cfg = setup(dir.path(), &prefix);
    let first = build(&cfg);
    assert_eq!(first.secret_scan_bytes_reused, 0);
    let kb = Path::new(&cfg.kb_root);
    let raw = archive_plan(kb);
    assert!(!raw.contains("EarlierValue88"));
    assert!(!raw.contains("CrossBatch99"));
    let other = PREFIX
        .replace("main", "other")
        .replace("oldmarker", "EarlierValue88!");
    fs::write(dir.path().join("sessions/rollout-other.jsonl"), &other).unwrap();
    let unchanged = build(&cfg);
    assert!(unchanged.secret_scan_bytes_reused >= 70_000);
    assert!(search(&cfg, "EarlierValue88").is_empty());
    append(
        dir.path(),
        &TAIL.replace("tailmarker", "EarlierValue88! 和 password=CrossBatch99!"),
    );
    let next = build(&cfg);
    assert!(next.secret_scan_bytes_reused >= 70_000);
    assert_eq!(next.files_appended, 1);
    assert!(search(&cfg, "EarlierValue88").is_empty());
    assert!(search(&cfg, "CrossBatch99").is_empty());
    let fresh = Config {
        kb_root: dir.path().join("fresh").to_string_lossy().into_owned(),
        ..cfg.clone()
    };
    assert_eq!(build(&fresh).secret_scan_bytes_reused, 0);
    let read = |path: &Path| {
        Database::open_readonly(path)
            .unwrap()
            .load_all_source_records()
            .unwrap()
    };
    assert_eq!(read(kb), read(Path::new(&fresh.kb_root)));
    assert_eq!(run_lint(kb).unwrap().leak_count, 0);
}

fn archive_plan(kb: &Path) -> String {
    Database::open_readonly(kb)
        .unwrap()
        .get_meta("jsonl_secret_replay_v1")
        .unwrap()
        .unwrap()
}

#[test]
fn removed_offsets_malformed_cache_and_equal_length_edits_force_full_secret_scan() {
    let dir = TempDir::new().unwrap();
    let prefix = padded_prefix();
    let cfg = setup(dir.path(), &prefix);
    let kb = Path::new(&cfg.kb_root);
    build(&cfg);
    let mut data: serde_json::Value = serde_json::from_str(&archive_plan(kb)).unwrap();
    let entry = data.as_object_mut().unwrap().values_mut().next().unwrap();
    assert!(!entry["lines"].as_array().unwrap().is_empty());
    entry["lines"] = serde_json::json!([]);
    for (n, broken) in [data.to_string(), "{".to_owned()].iter().enumerate() {
        Database::open(kb)
            .unwrap()
            .set_meta("jsonl_secret_replay_v1", broken)
            .unwrap();
        append(
            dir.path(),
            &TAIL.replace("tailmarker", &format!("EarlierValue88! 复核 {n}")),
        );
        assert_eq!(build(&cfg).secret_scan_bytes_reused, 0);
        assert!(search(&cfg, "EarlierValue88").is_empty());
    }
    let path = dir.path().join("sessions/rollout-main.jsonl");
    let updated = fs::read_to_string(&path)
        .unwrap()
        .replace("EarlierValue88", "RevisedValue77");
    fs::write(&path, updated).unwrap();
    append(dir.path(), EVENT);
    let rewritten = build(&cfg);
    assert_eq!(rewritten.secret_scan_bytes_reused, 0);
    assert_eq!(rewritten.files_appended, 0);
    assert!(search(&cfg, "RevisedValue77").is_empty());
    fs::write(&path, PREFIX).unwrap();
    assert_eq!(build(&cfg).secret_scan_bytes_reused, 0);
    assert_eq!(archive_plan(kb), "{}");
}

#[test]
fn unfinished_jsonl_line_cannot_be_replayed_as_a_complete_prefix() {
    let dir = TempDir::new().unwrap();
    let mut raw = padded_prefix();
    raw.push_str("{\"type\":\"note\",\"password\":\"Part");
    let cfg = setup(dir.path(), &raw);
    build(&cfg);
    assert_eq!(archive_plan(Path::new(&cfg.kb_root)), "{}");
    append(
        dir.path(),
        &format!(
            "ialSecret991!\"}}\n{}",
            TAIL.replace("tailmarker", "PartialSecret991!")
        ),
    );
    assert_eq!(build(&cfg).secret_scan_bytes_reused, 0);
    assert!(search(&cfg, "PartialSecret991").is_empty());
}
