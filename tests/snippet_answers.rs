use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::recall::{run_search, show_at, SearchOptions};
use serde_json::json;
use std::fs;
use tempfile::TempDir;

fn answer_snippet(query: &str, opening: &str, conclusion: &str) -> String {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    let background = "背景资料按日期归档，方便在需要时回看。".repeat(18);
    assert!((300..=400).contains(&background.chars().count()));
    let answer = format!("{opening}{background}{conclusion}");
    let topic = query.split_whitespace().next().unwrap();
    let progress = format!("正在核对 {topic}，回归测试 12 项通过，暂选直连模式。");
    let turns = [
        ("user", "请汇总刚才的工作。"),
        ("commentary", progress.as_str()),
        ("final_answer", answer.as_str()),
        ("user", "再处理另一项 CloudDesk 的任务。"),
        (
            "final_answer",
            "CloudDesk 回归测试 39 项通过，真机验证通过。最终决定采用并行发送。",
        ),
    ];
    let meta = json!({"type":"session_meta","timestamp":1765000000,
        "payload":{"session_id":"summary","cwd":"/work/demo"}});
    let mut lines = vec![meta.to_string()];
    for (i, (kind, text)) in turns.into_iter().enumerate() {
        let payload = if kind == "user" {
            json!({"type":"message","role":"user","content":text})
        } else {
            json!({"type":"message","role":"assistant","phase":kind,"content":text})
        };
        let item = json!({"type":"response_item","timestamp":1765000001+i,"payload":payload});
        lines.push(item.to_string());
    }
    fs::write(src.join("rollout-summary.jsonl"), lines.join("\n") + "\n").unwrap();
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
    let opts = SearchOptions {
        query: query.into(),
        ..SearchOptions::default()
    };
    let (mut hits, _, _) = run_search(&cfg, dir.path(), &opts).unwrap();
    assert_eq!(hits.len(), 1);
    let hit = hits.pop().unwrap();
    // Adding distant evidence must not move the reference away from the query.
    let location = "assistant #1 @ char 0";
    assert_eq!(hit.match_location.as_deref(), Some(location));
    let reference = hit.reference.as_deref().unwrap();
    assert_eq!(reference.split_once('~').unwrap().0, location);
    let focused = show_at(
        dir.path(),
        &hit.canonical_id,
        &reference.parse().unwrap(),
        400,
    )
    .unwrap()
    .unwrap();
    assert!(focused.contains(opening), "{focused}");
    let snippet = hit.snippet;
    assert!(snippet.chars().count() <= 260, "{snippet}");
    assert!(snippet.contains(topic), "{snippet}");
    for unrelated in [
        "12 项",
        "直连模式",
        "CloudDesk",
        "39 项",
        "真机验证通过",
        "并行发送",
    ] {
        assert!(!snippet.contains(unrelated), "{snippet}");
    }
    snippet
}

#[test]
fn verification_keeps_the_pass_count_and_the_unverified_device_check() {
    let snippet = answer_snippet(
        "RiverGauge 最后验证结果是什么",
        "RiverGauge 本次验证覆盖启动前后的水位读数。",
        "回归测试 78 项通过，真机尚未验证。",
    );
    assert!(snippet.contains("回归测试 78 项通过"), "{snippet}");
    assert!(snippet.contains("真机尚未验证"), "{snippet}");
}

#[test]
fn final_choice_survives_a_long_background_in_the_matched_answer() {
    let snippet = answer_snippet(
        "QuartzDriver 最后采用什么方案",
        "QuartzDriver 的两种调度方案各有适用场景。",
        "最终决定采用串行队列。",
    );
    assert!(snippet.contains("最终决定采用串行队列"), "{snippet}");
}

#[test]
fn a_new_heading_ends_the_scope_of_the_matching_topic() {
    let snippet = answer_snippet(
        "QuartzDriver 最后采用什么方案",
        "QuartzDriver 的两种调度方案各有适用场景。",
        "最终决定采用串行队列。\n## AnotherProject\n最终决定采用并行发送。",
    );
    assert!(snippet.contains("最终决定采用串行队列"), "{snippet}");
}
