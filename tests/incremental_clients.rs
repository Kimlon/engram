use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::db::{Database, SourceRecordRow};
use engram::model::BuildSummary;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const PREFIX: &str = r#"{"type":"summary","summary":"First summary"}
{"type":"user","sessionId":"thread","cwd":"/before","timestamp":1765000002,"message":{"content":"oldmarker"}}
{"type":"assistant","timestamp":1765000003,"message":{"content":"First reply"}}
"#;
const TAIL: &str = r#"{"type":"summary","summary":"Later summary","timestamp":1765000001}
{"type":"user","isSidechain":true,"message":{"content":"hidden"}}
{"type":"user","cwd":"/after","timestamp":1765000004,"message":{"content":"Follow-up"}}
{"type":"assistant","timestamp":1765000005,"message":{"content":[{"type":"text","text":"tailmarker"}]}}
"#;

struct Log {
    dir: TempDir,
    path: PathBuf,
}

impl Log {
    fn new(prefix: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sessions/log.jsonl");
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, prefix).unwrap();
        let log = Self { dir, path };
        assert_eq!(log.build("kb").files_appended, 0);
        log
    }

    fn append(&self, tail: &str) -> BuildSummary {
        fs::OpenOptions::new()
            .append(true)
            .open(&self.path)
            .unwrap()
            .write_all(tail.as_bytes())
            .unwrap();
        self.build("kb")
    }

    fn build(&self, name: &str) -> BuildSummary {
        let kb = self.dir.path().join(name);
        let cfg = Config {
            kb_root: kb.display().to_string(),
            sources_only: true,
            sources: vec![SourceConfig {
                agent: "claude".into(),
                root: self.path.parent().unwrap().display().to_string(),
            }],
            ..Config::default()
        };
        let result = run_build(
            &cfg,
            &kb,
            &BuildOptions {
                quiet: true,
                ..BuildOptions::default()
            },
        )
        .unwrap();
        assert_eq!(result.files_failed, 0, "{:?}", result.warnings);
        assert_eq!(result.sessions_total, 1);
        result
    }

    fn compare_to_full_parse(&self) -> SourceRecordRow {
        fn read(kb: &Path) -> SourceRecordRow {
            let db = Database::open_readonly(kb).unwrap();
            let mut rows = db.load_all_source_records().unwrap();
            assert_eq!(rows.len(), 1);
            rows.pop().unwrap()
        }
        assert_eq!(self.build("fresh").files_appended, 0);
        let actual = read(&self.dir.path().join("kb"));
        assert_eq!(actual, read(&self.dir.path().join("fresh")));
        actual
    }
}

#[test]
fn claude_resumes_twice_and_preserves_summary_metadata_and_turns() {
    let prefix = PREFIX.replace('\n', "\r\n");
    let log = Log::new(&prefix);
    let first = log.append(TAIL);
    assert_eq!(first.files_appended, 1);
    assert_eq!(first.jsonl_bytes_reused, prefix.len() as u64);
    let second = log.append("{\"type\":\"user\",\"message\":{\"content\":\"Last turn\"}}\n");
    assert_eq!(second.files_appended, 1);
    assert_eq!(
        second.jsonl_bytes_reused,
        (prefix.len() + TAIL.len()) as u64
    );
    let row = log.compare_to_full_parse();
    assert_eq!(row.title, "First summary");
    assert_eq!(row.cwd, "/after");
    assert_eq!(row.canonical_id, "claude:thread");
    assert_eq!((row.start, row.end), (1765000001.0, 1765000005.0));
    assert_eq!(row.prompts, ["oldmarker", "Follow-up", "Last turn"]);
    assert_eq!(row.asst, ["First reply", "tailmarker"]);
    assert_eq!(row.timeline.len(), 5);
}

#[test]
fn claude_prefix_rewrite_forces_full_decode_even_when_file_grows() {
    let log = Log::new(PREFIX);
    fs::write(&log.path, PREFIX.replace("oldmarker", "newmarker")).unwrap();
    let update = log.append(TAIL);
    assert_eq!(update.files_appended, 0);
    assert_eq!(update.jsonl_bytes_reused, 0);
    assert_eq!(log.compare_to_full_parse().prompts[0], "newmarker");
}

#[test]
fn claude_does_not_checkpoint_unsafe_prefixes() {
    let missing_timestamp = PREFIX
        .replace(",\"timestamp\":1765000002", "")
        .replace(",\"timestamp\":1765000003", "");
    for (label, prefix, repair) in [
        ("missing timestamp", missing_timestamp, ""),
        ("no newline", PREFIX.trim_end().to_string(), "\n"),
        ("partial record", format!("{PREFIX}{{\"type\":\"\""), "}\n"),
        ("malformed", format!("{PREFIX}{{bad}}\n"), ""),
        ("blank summary", PREFIX.replace("First summary", " "), ""),
        (
            "sanitized prefix",
            PREFIX.replace("oldmarker", "password=TestValue55!"),
            "",
        ),
    ] {
        let log = Log::new(&prefix);
        let update = log.append(&format!("{repair}{TAIL}"));
        assert_eq!(update.files_appended, 0, "{label}");
        assert_eq!(update.jsonl_bytes_reused, 0, "{label}");
        log.compare_to_full_parse();
    }
}

#[test]
fn claude_new_secret_context_also_masks_reused_turns() {
    let prefix = PREFIX.replace("oldmarker", "TestMarker99!");
    let log = Log::new(&prefix);
    let update = log.append(&TAIL.replace("tailmarker", "password=TestMarker99!"));
    assert_eq!(update.files_appended, 1);
    assert_eq!(update.jsonl_bytes_reused, prefix.len() as u64);
    let row = log.compare_to_full_parse();
    assert!(!row.prompts[0].contains("TestMarker99"));
    assert!(!row.asst[1].contains("TestMarker99"));
}

#[test]
fn claude_cached_prefix_is_invalidated_by_cross_file_redaction() {
    let log = Log::new(&PREFIX.replace("oldmarker", "TestMarker99!"));
    let other = log.path.with_file_name("context.jsonl");
    fs::write(
        other,
        r#"{"type":"user","isSidechain":true,"message":{"content":"password=TestMarker99!"}}
"#,
    )
    .unwrap();
    assert_eq!(log.build("kb").files_skipped_cached, 1);
    let db = Database::open_readonly(&log.dir.path().join("kb")).unwrap();
    let rows = db.load_all_source_records().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].prompts[0].contains("TestMarker99"));
    drop(db);
    let update = log.append(TAIL);
    assert_eq!(update.files_appended, 0);
    assert_eq!(update.jsonl_bytes_reused, 0);
    log.compare_to_full_parse();
}

#[test]
fn claude_first_summary_after_append_keeps_the_original_working_directory() {
    let log = Log::new(PREFIX.split_once('\n').unwrap().1);
    let update = log.append(&TAIL.replace(",\"cwd\":\"/after\"", ""));
    assert_eq!(update.files_appended, 1);
    let row = log.compare_to_full_parse();
    assert_eq!(row.title, "Later summary");
    assert_eq!(row.cwd, "/before");
    assert_eq!(row.canonical_id, "claude:thread");
}

#[test]
fn claude_append_with_a_split_turn_resets_the_next_checkpoint() {
    let log = Log::new(PREFIX);
    let (head, rest) = TAIL.split_once("tailmarker").unwrap();
    assert_eq!(log.append(head).files_appended, 1);
    let update = log.append(&format!("tailmarker{rest}"));
    assert_eq!(update.files_appended, 0);
    assert_eq!(update.jsonl_bytes_reused, 0);
    let row = log.compare_to_full_parse();
    assert_eq!(row.asst, ["First reply", "tailmarker"]);
    assert_eq!(row.prompts, ["oldmarker", "Follow-up"]);
}
