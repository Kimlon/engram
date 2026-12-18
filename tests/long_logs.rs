use engram::adapters::{discover_with_report, parse_codex};
use engram::builder::{run_build, run_lint, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::Database;
use engram::model::BuildSummary;
use engram::recall::{run_search, SearchOptions};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

const MIB: usize = 1024 * 1024;
const MESSAGE_CHARS: usize = 262_144;

fn setup(dir: &TempDir) -> (Config, PathBuf) {
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    let cfg = Config {
        kb_root: dir.path().join("kb").to_string_lossy().into_owned(),
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: src.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    (cfg, src.join("rollout-long.jsonl"))
}

fn write_log(path: &Path, prompt: &str, answer: &str) {
    let mut file = fs::File::create(path).unwrap();
    let meta = json!({"type":"session_meta","timestamp":1765000000,
        "payload":{"session_id":"long","cwd":"/example/logs"}});
    writeln!(file, "{meta}").unwrap();
    for (role, content) in [("user", prompt), ("assistant", answer)] {
        let item = json!({"type":"response_item","timestamp":1765000001,
            "payload":{"type":"message","role":role,"content":content}});
        writeln!(file, "{item}").unwrap();
    }
}

fn build(cfg: &Config) -> BuildSummary {
    run_build(
        cfg,
        Path::new(&cfg.kb_root),
        &BuildOptions {
            quiet: true,
            ..BuildOptions::default()
        },
    )
    .unwrap()
}

#[test]
fn jsonl_discovery_accepts_256_mib_and_probe_reports_overflow() {
    let dir = TempDir::new().unwrap();
    let (cfg, path) = setup(&dir);
    let max = (256 * MIB) as u64;
    // Only discovery sees the sparse file at the limit. Never parse it.
    let sparse = fs::File::create(&path).unwrap();
    sparse.set_len(max).unwrap();
    for agent in ["codex", "claude"] {
        let mut source = cfg.sources[0].clone();
        source.agent = agent.into();
        let report = discover_with_report(&[source], false);
        assert!(report.skipped_files.is_empty(), "{agent}");
        assert_eq!(report.sources[0].files, std::slice::from_ref(&path));
    }

    sparse.set_len(max + 1).unwrap();
    drop(sparse);
    let report = discover_with_report(&cfg.sources, false);
    assert!(report.sources.is_empty());
    assert_eq!(report.skipped_files.len(), 1);
    let skipped = &report.skipped_files[0];
    assert_eq!(skipped.path, path);
    assert_eq!(skipped.size_bytes, max + 1);
    assert_eq!(skipped.limit_bytes, max);
    assert!(skipped.explicit_source);

    let config_path = dir.path().join("config.json");
    cfg.save(Some(&config_path)).unwrap();
    let probe = Command::new(env!("CARGO_BIN_EXE_engram"))
        .arg("--config")
        .arg(config_path)
        .args(["probe", "--json"])
        .output()
        .unwrap();
    assert!(!probe.status.success());
    let results: Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(results["skipped_files"][0]["limit_bytes"], max);
    assert_eq!(results["skipped_files"][0]["size_bytes"], max + 1);
    assert_eq!(results["parse_errors"], 0);
}

#[test]
fn oversized_line_fails_without_replacing_the_last_good_transcript() {
    let dir = TempDir::new().unwrap();
    let (cfg, path) = setup(&dir);
    write_log(&path, "Check the export", "lastgoodmarker");
    assert_eq!(build(&cfg).files_failed, 0);

    write_log(&path, "Check a broken export", "partialmarker");
    // A syntactically valid but oversized event must not be silently skipped.
    let append_event = |line_bytes| {
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        let event = r#"{"type":"event_msg"}"#;
        writeln!(file, "{event}{}", " ".repeat(line_bytes - event.len() - 1)).unwrap();
    };
    append_event(4 * MIB);
    assert!(parse_codex(&path).unwrap().is_some());
    append_event(4 * MIB + 2);
    assert!(parse_codex(&path).is_err());
    let failed = build(&cfg);
    assert_eq!(failed.files_failed, 1, "{:?}", failed.warnings);
    assert!(failed
        .warnings
        .iter()
        .any(|w| w.contains("rollout-long.jsonl")));
    let answer = || {
        Database::open_readonly(Path::new(&cfg.kb_root))
            .unwrap()
            .load_winning_source_record("codex:long")
            .unwrap()
            .unwrap()
            .asst
    };
    assert_eq!(answer(), ["lastgoodmarker"]);
    write_log(&path, "Check the repaired export", "fixedmarker");
    assert_eq!(build(&cfg).files_failed, 0);
    assert_eq!(answer(), ["fixedmarker"]);
}

#[test]
fn message_limit_counts_unicode_characters_and_includes_the_notice() {
    let dir = TempDir::new().unwrap();
    let (_, path) = setup(&dir);
    let exact = "界".repeat(MESSAGE_CHARS);
    write_log(&path, &exact, &format!("首{exact}尾"));
    let parsed = parse_codex(&path).unwrap().unwrap();
    assert_eq!(parsed.truncated_messages, 1);
    assert!(parsed.prompts[0] == exact);
    let reply = &parsed.asst[0];
    assert_eq!(reply.chars().count(), MESSAGE_CHARS);
    assert!(reply.starts_with('首') && reply.ends_with('尾'));
    assert!(reply.contains("truncated") || reply.contains("截断") || reply.contains('…'));
}

#[test]
fn long_transcript_tracks_health_scrubs_both_directions_and_indexes_the_tail() {
    let dir = TempDir::new().unwrap();
    let (cfg, path) = setup(&dir);
    // The second assignment is past 2 MiB and outside both retained ends.
    // A full line scan is required to scrub its bare copy in the earlier turn.
    let pad = "sample log ".repeat(24_000);
    let middle = " ".repeat(2 * MIB);
    let prompt = "Front context password=FrontDelta77! and later BackGamma88! here";
    let reply =
        format!("headmarker FrontDelta77! {pad}{middle}password=BackGamma88! {pad} tailmarker");
    write_log(&path, prompt, &reply);
    let built = build(&cfg);
    assert_eq!(built.files_failed, 0, "{:?}", built.warnings);
    assert!(built.warnings.iter().any(|w| w.contains("1 truncated")));
    let kb = Path::new(&cfg.kb_root);
    let db = Database::open_readonly(kb).unwrap();
    let health = db.health(&[]).unwrap();
    assert_eq!(health["codex"].truncated_messages, 1);
    let record = db
        .load_winning_source_record("codex:long")
        .unwrap()
        .unwrap();
    assert_eq!(record.truncated_messages, 1);
    assert!(record.asst[0].starts_with("headmarker"));
    assert!(record.asst[0].ends_with("tailmarker"));
    for text in record.prompts.iter().chain(&record.asst) {
        assert!(!text.contains("FrontDelta77"));
        assert!(!text.contains("BackGamma88"));
    }
    drop(db);
    let (hits, _, _) = run_search(
        &cfg,
        kb,
        &SearchOptions {
            query: "tailmarker".into(),
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].tier, 3);
    assert!(hits[0].snippet.contains("tailmarker"));
    assert_eq!(run_lint(kb).unwrap().leak_count, 0);
}

#[test]
fn upgrade_rescans_previously_clean_files_with_narrower_secret_scan_limits() {
    let dir = TempDir::new().unwrap();
    let (cfg, path) = setup(&dir);
    write_log(
        &path,
        "first session",
        &format!(
            "{}password=UpgradeGamma77! {}",
            " .".repeat(1_060_000),
            " .".repeat(70_000)
        ),
    );
    assert_eq!(build(&cfg).files_failed, 0);
    let kb = Path::new(&cfg.kb_root);
    {
        let db = Database::open(kb).unwrap();
        db.set_meta("redact_rules_version", "3").unwrap();
        db.conn
            .execute("UPDATE file_secret_cache SET has_secrets=0", [])
            .unwrap();
    }
    let other = path.with_file_name("rollout-other.jsonl");
    let user = json!({"type":"response_item","timestamp":1765000001,
        "payload":{"type":"message","role":"user","content":"Check UpgradeGamma77! again"}});
    fs::write(&other, format!("{user}\n")).unwrap();
    assert_eq!(build(&cfg).files_failed, 0);
    let records = Database::open_readonly(kb)
        .unwrap()
        .load_all_source_records()
        .unwrap();
    assert_eq!(records.len(), 2);
    assert!(!records
        .iter()
        .flat_map(|r| &r.prompts)
        .any(|p| p.contains("UpgradeGamma77")));
}
