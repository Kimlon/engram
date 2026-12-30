//! A shell directory comparison and an explicit password can contain the
//! same path. Only the latter should mask that path throughout the archive.
use engram::builder::{run_build, run_lint, BuildOptions};
use engram::config::Config;
use engram::db::Database;
use engram::recall::{run_search, SearchOptions};
use serde_json::json;
use std::fs;

const PROJECT: &str = "/Users/demo/Documents/QuartzBox";
const OTHER: &str = "/Users/demo/Documents/QuartzBox-other";

#[test]
fn shell_pwd_comparison_preserves_workspace_until_a_password_names_the_path() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("logs");
    let kb = tmp.path().join("kb");
    fs::create_dir(&source).unwrap();
    let cfg: Config = serde_json::from_value(json!({
        "kb_root":kb, "sources_only":true,
        "sources":[{"agent":"codex","root":source}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}
    }))
    .unwrap();
    let add = |id: &str, cwd: &str, prompt: &str, total: usize| {
        let ts = 1_796_083_200 + total * 10;
        let meta =
            json!({"type":"session_meta","timestamp":ts,"payload":{"session_id":id,"cwd":cwd}});
        let user = json!({"type":"response_item","timestamp":ts+1,
            "payload":{"type":"message","role":"user","content":prompt}});
        let reply = json!({"type":"response_item","timestamp":ts+2,
            "payload":{"type":"message","role":"assistant","content":"QuartzCache 默认关闭。"}});
        fs::write(
            source.join(format!("rollout-{id}.jsonl")),
            format!("{meta}\n{user}\n{reply}\n"),
        )
        .unwrap();
        let stats = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
        assert_eq!(stats.sessions_total, total);
        assert_eq!(stats.files_failed, 0);
    };
    let scoped = |cwd: &str| {
        let opts = SearchOptions {
            cwd: Some(cwd.into()),
            query: "QuartzCache".into(),
            limit: 5,
            ..Default::default()
        };
        run_search(&cfg, &kb, &opts)
            .unwrap()
            .0
            .into_iter()
            .map(|hit| hit.canonical_id)
            .collect::<Vec<_>>()
    };
    add("work", PROJECT, &format!("检查目录 {PROJECT}"), 1);
    assert_eq!(scoped(PROJECT), ["codex:work"]);
    add("shell", OTHER, &format!("test \"$PWD\" = {PROJECT}"), 2);
    assert_eq!(scoped(PROJECT), ["codex:work"]);
    assert_eq!(scoped(OTHER), ["codex:shell"]);

    // A v5 cache has already lost the directory. Re-masking that cached
    // string cannot restore it. The original source is still available.
    {
        let db = Database::open(&kb).unwrap();
        db.set_meta("redact_rules_version", "5").unwrap();
        for table in ["source_records", "sessions"] {
            assert_eq!(
                db.conn
                    .execute(
                        &format!("UPDATE {table} SET cwd='***' WHERE canonical_id='codex:work'"),
                        [],
                    )
                    .unwrap(),
                1
            );
        }
    }
    assert!(scoped(PROJECT).is_empty());
    let upgraded = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(scoped(PROJECT), ["codex:work"]);
    assert_eq!(
        (upgraded.files_parsed, upgraded.files_skipped_cached),
        (1, 1)
    );
    let warm = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!((warm.files_parsed, warm.files_skipped_cached), (0, 2));

    add("explicit", "/work/third", &format!("password={PROJECT}"), 3);
    assert!(scoped(PROJECT).is_empty());
    let db = Database::open_readonly(&kb).unwrap();
    for id in ["work", "shell", "explicit"] {
        let row = db.get_session_by_id_or_prefix(id).unwrap().unwrap();
        if id == "work" {
            assert_eq!(row.cwd, "***");
        }
        assert!(!row.prompts.join("\n").contains(PROJECT));
        let snapshot = fs::read_to_string(kb.join(&row.raw_md_path)).unwrap();
        assert!(!snapshot.contains(PROJECT));
    }
    let lint = run_lint(&kb).unwrap();
    assert!(lint.db_rows_checked > 0 && lint.files_checked > 0);
    assert_eq!(lint.leak_count + lint.structural_errors + lint.io_errors, 0);
}
