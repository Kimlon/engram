use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::extract::est_tokens;
use engram::model::SearchHit;
use engram::recall::{run_search, show_session_configured, SearchOptions};
use serde_json::json;
use std::{fs, path::Path};
use tempfile::TempDir;

const PROJECT: &str = "/work/lighthouse";

fn session(src: &Path, id: &str, cwd: &str, order: usize, turns: &[(&str, &str)]) {
    let start = 1_765_000_000 + 60 * order;
    let meta = json!({"type":"session_meta","timestamp":start,
        "payload":{"session_id":id,"cwd":cwd}});
    let mut lines = vec![meta.to_string()];
    for (i, &(kind, text)) in turns.iter().enumerate() {
        let payload = if kind == "user" {
            json!({"type":"message","role":"user","content":text})
        } else {
            json!({"type":"message","role":"assistant","phase":kind,"content":text})
        };
        let item = json!({"type":"response_item","timestamp":start+i+1,"payload":payload});
        lines.push(item.to_string());
    }
    fs::write(
        src.join(format!("rollout-{id}.jsonl")),
        lines.join("\n") + "\n",
    )
    .unwrap();
}

fn archive(seed: impl FnOnce(&Path)) -> (TempDir, Config) {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    seed(&src);
    let cfg = Config {
        kb_root: dir.path().to_string_lossy().into_owned(),
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: src.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    let build = run_build(&cfg, dir.path(), &BuildOptions::default()).unwrap();
    assert_eq!(build.files_failed, 0, "{:?}", build.warnings);
    (dir, cfg)
}

fn search(cfg: &Config, query: &str, use_synonyms: bool) -> Vec<SearchHit> {
    let options = SearchOptions {
        query: query.into(),
        cwd: Some(PROJECT.into()),
        use_synonyms,
        ..SearchOptions::default()
    };
    run_search(cfg, Path::new(&cfg.kb_root), &options)
        .unwrap()
        .0
}

#[test]
fn a_chinese_question_ranks_both_english_concepts_above_partial_matches() {
    let (_dir, cfg) = archive(|src| {
        let target = [
            ("user", "Which workflow did we pick?"),
            (
                "final_answer",
                "Use the debugging skills from the quartz toolkit.",
            ),
        ];
        session(src, "toolkit", PROJECT, 0, &target);
        for i in 0..9 {
            let topic = ["bug report", "排版技能", "网络调试"][i % 3];
            let turns = [("user", topic), ("final_answer", "已确认。")];
            session(src, &format!("partial-{i}"), PROJECT, i + 1, &turns);
        }
    });
    let hits = search(&cfg, "上次用的是哪个调试技能？", true);
    assert_eq!(hits[0].canonical_id, "codex:toolkit", "{hits:?}");
    assert!(hits[0].snippet.contains("quartz toolkit"));
}

#[test]
fn disabling_synonyms_keeps_only_literal_matches() {
    let (_dir, cfg) = archive(|src| {
        let turns = [
            ("user", "Trace review"),
            ("final_answer", "Enable debugging."),
        ];
        session(src, "trace", PROJECT, 0, &turns);
    });
    assert_eq!(search(&cfg, "调试", true)[0].canonical_id, "codex:trace");
    assert!(search(&cfg, "调试", false).is_empty());
    assert_eq!(
        search(&cfg, "debugging", false)[0].canonical_id,
        "codex:trace"
    );
}

fn old_artifact(report: &str) -> (TempDir, Config) {
    archive(|src| {
        let mut turns = vec![
            ("user", "请完成 BrightRelay 的修复。"),
            ("commentary", "正在查看配置。"),
            ("commentary", "正在重现问题。"),
            ("commentary", "正在更新实现。"),
            ("commentary", "正在补充用例。"),
            ("commentary", "正在运行测试。"),
            ("final_answer", report),
        ];
        // The requested reply must survive outside the last six assistant messages.
        for topic in [
            "菜单", "图标", "字重", "布局", "文案", "配色", "行距", "字号",
        ] {
            turns.extend([("user", topic), ("final_answer", "已检查。")]);
        }
        turns.extend([
            ("user", "接下来更新 NightClock。"),
            (
                "final_answer",
                "已提交 e98ac72，修改 src/clock.rs，发布 v8.1.0。",
            ),
        ]);
        session(src, "history", PROJECT, 0, &turns);
        let outside = [
            ("user", "BrightRelay 的提交哈希是什么？"),
            (
                "final_answer",
                "BrightRelay 已提交 2a9cf11，修改 src/fork.rs，发布 v9.0.0。",
            ),
        ];
        session(src, "fork", "/work/lighthouse-fork", 1, &outside);
    })
}

#[test]
fn commit_evidence_points_to_the_original_answer_and_keeps_its_prompt_in_order() {
    let (dir, cfg) = old_artifact("修复已提交 a42b73d，测试通过。");
    let query = "BrightRelay 的提交哈希是什么？";
    let hits = search(&cfg, query, true);
    assert_eq!(hits.len(), 1, "{hits:?}");
    let hit = &hits[0];
    assert_eq!(hit.canonical_id, "codex:history");
    assert!(hit.snippet.contains("a42b73d"), "{hit:?}");
    assert!(
        hit.match_location
            .as_deref()
            .unwrap()
            .starts_with("assistant #5 @ char "),
        "{hit:?}"
    );
    let text = show_session_configured(
        &cfg,
        dir.path(),
        &hit.canonical_id,
        "timeline",
        Some(query),
        1200,
    )
    .unwrap()
    .unwrap();
    let prompt = text.find("请完成 BrightRelay").expect("missing prompt");
    let reply = text.find("assistant #5 ").expect("missing original turn");
    let commit = text.find("a42b73d").expect("missing commit");
    assert!(prompt < reply && reply < commit, "{text}");
    assert!(est_tokens(&text) <= 1200);
}

#[test]
fn file_and_version_questions_ignore_a_more_recent_unrelated_release() {
    let (_dir, cfg) = old_artifact("已修改 src/bridge.rs，发布 v3.7.1。");
    for (query, artifact) in [
        ("BrightRelay 修改了哪个文件？", "src/bridge.rs"),
        ("BrightRelay 发布了哪个版本？", "v3.7.1"),
    ] {
        let hits = search(&cfg, query, true);
        assert!(hits[0].snippet.contains(artifact), "{query}: {hits:?}");
    }
}
