use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::model::{Role, SearchHit};
use engram::recall::{run_search, show_at, SearchOptions};
use serde_json::json;
use std::{fs, path::Path};
use tempfile::TempDir;

const PROJECT: &str = "/demo/jasper";

fn archive(rows: &[(&str, &str, &str, &str)]) -> (TempDir, Config) {
    let root = TempDir::new().unwrap();
    for (i, (id, cwd, prompt, reply)) in rows.iter().enumerate() {
        let ts = 1_765_000_000 + i * 60;
        let meta = json!({"type":"session_meta","timestamp":ts,
            "payload":{"session_id":id,"cwd":cwd}});
        let user = json!({"type":"response_item","timestamp":ts+1,
            "payload":{"type":"message","role":"user","content":prompt}});
        let answer = json!({"type":"response_item","timestamp":ts+2,
            "payload":{"type":"message","role":"assistant","phase":"final_answer","content":reply}});
        fs::write(
            root.path().join(format!("rollout-{id}.jsonl")),
            format!("{meta}\n{user}\n{answer}\n"),
        )
        .unwrap();
    }
    let cfg = Config {
        kb_root: root.path().join("kb").to_string_lossy().into_owned(),
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: root.path().to_string_lossy().into_owned(),
        }],
        sources_only: true,
        ..Config::default()
    };
    let build = run_build(&cfg, Path::new(&cfg.kb_root), &BuildOptions::default()).unwrap();
    assert_eq!(build.sessions_total, rows.len());
    (root, cfg)
}

fn hits(
    cfg: &Config,
    query: &str,
    role: Option<Role>,
    offset: usize,
    limit: usize,
) -> Vec<SearchHit> {
    run_search(
        cfg,
        Path::new(&cfg.kb_root),
        &SearchOptions {
            query: query.into(),
            cwd: Some(PROJECT.into()),
            role,
            offset,
            limit,
            ..Default::default()
        },
    )
    .unwrap()
    .0
}

#[test]
fn speaker_paraphrases_keep_the_latest_user_correction_ahead_of_stale_quotes() {
    let (_root, cfg) = archive(&[
        (
            "old",
            PROJECT,
            "雪松缓存保留期设为 90 天。我后来把雪松缓存保留期改成了多少？",
            "已记录。",
        ),
        (
            "current",
            PROJECT,
            "更正，雪松缓存保留期改为 14 天。",
            "收到，会保留 14 天。",
        ),
        (
            "echo",
            PROJECT,
            "请复述旧说明。",
            "我后来把雪松缓存保留期改成了多少？旧版本的雪松缓存保留期是 90 天。",
        ),
        (
            "other",
            "/demo/jasper-other",
            "更正，雪松缓存保留期改为 30 天。",
            "记下了。",
        ),
    ]);
    for q in [
        "我后来把雪松缓存保留期改成了多少？",
        "雪松缓存保留期我后来怎么纠正的？",
    ] {
        let all = hits(&cfg, q, None, 0, 10);
        assert_eq!(all[0].id, "current", "{q} {all:?}");
        assert_eq!(all[0].match_field, "prompt");
        assert!(all[0].snippet.contains("14 天"));
        assert!(!all[0].snippet.contains("90 天"));
        assert_eq!(all.len(), 3);
        for (i, hit) in all.iter().enumerate() {
            assert_eq!(hits(&cfg, q, None, i, 1)[0].id, hit.id);
        }
    }
    assert_eq!(
        hits(&cfg, "雪松缓存保留期设为 90 天", None, 0, 1)[0].id,
        "old"
    );
    assert_eq!(
        hits(&cfg, "雪松缓存保留期", Some(Role::Assistant), 0, 1)[0].id,
        "echo"
    );
}

#[test]
fn an_assistant_answer_in_the_middle_outranks_an_unanswered_prompt_for_the_symbol() {
    let filler = "描述背景条件，保留上下文。".repeat(560);
    let answer = format!("{filler} MapFlushError 用延迟排队解决。{filler}");
    let (_root, cfg) = archive(&[
        ("resolved", PROJECT, "修复地图导出", &answer),
        (
            "repeated",
            PROJECT,
            "MapFlushError 怎么解决？MapFlushError 怎么解决？",
            "待确认。",
        ),
    ]);
    for q in [
        "你上次怎么解决 MapFlushError？",
        "你当时是如何处理 MapFlushError 的？",
    ] {
        let list = hits(&cfg, q, None, 0, 5);
        assert_eq!(list[0].id, "resolved", "{q} {list:?}");
        assert_eq!(list[0].match_field, "assistant");
        assert!(list[0].snippet.contains("延迟排队"));
    }
}

#[test]
fn a_long_answer_anchors_the_shared_topic_and_keeps_a_recoverable_unicode_reference() {
    let filler = "记录说明，等待分析。".repeat(550);
    let intro = format!("İ 报告封面 TicketSynchronizer 的历史。{filler}");
    let answer = format!("{intro}TicketSynchronizer 的延迟来源是串行解析。{filler}");
    let (_root, cfg) = archive(&[("combined", PROJECT, "分析结果", &answer)]);
    let hit = hits(&cfg, "TicketSynchronizer 延迟", None, 0, 1)
        .pop()
        .unwrap();
    assert!(hit.snippet.contains("串行解析"), "{}", hit.snippet);
    assert_eq!(
        hit.match_location.unwrap(),
        format!("assistant #0 @ char {}", intro.chars().count())
    );
    let opened = show_at(
        Path::new(&cfg.kb_root),
        &hit.canonical_id,
        &hit.reference.unwrap().parse().unwrap(),
        240,
    )
    .unwrap()
    .unwrap();
    assert!(opened.contains("串行解析"), "{opened}");
    let literal = hits(&cfg, "报告封面 TicketSynchronizer", None, 0, 1)
        .pop()
        .unwrap();
    assert!(literal.snippet.contains("报告封面"));
}

#[test]
fn correction_chain_understands_unprefixed_questions_and_explicit_prompt_filters() {
    use std::io::Write;
    let (root, cfg) = archive(&[(
        "period",
        PROJECT,
        "请调整 MangoRefresh 的刷新周期。",
        "刷新周期为 500ms。",
    )]);
    let mut log = fs::OpenOptions::new()
        .append(true)
        .open(root.path().join("rollout-period.jsonl"))
        .unwrap();
    let change = json!({"type":"response_item","timestamp":1765000003,
        "payload":{"type":"message","role":"user","content":"改为 250ms。"}});
    writeln!(log, "{change}").unwrap();
    drop(log);
    run_build(&cfg, Path::new(&cfg.kb_root), &BuildOptions::default()).unwrap();
    for q in [
        "MangoRefresh 的刷新周期改为多少？",
        "MangoRefresh 的刷新周期改成了多少？",
        "MangoRefresh 的刷新周期改成了什么？",
        "MangoRefresh 的刷新周期最后调整为多少？",
        "MangoRefresh 的刷新周期调整成了什么？",
        "MangoRefresh 的刷新周期调整成多少？",
        "我后来把 MangoRefresh 的刷新周期改成了多少？",
    ] {
        for role in [None, Some(Role::Prompt)] {
            let results = hits(&cfg, q, role, 0, 1);
            let first = &results[0];
            assert!(first.snippet.contains("250ms"), "{q} {role:?}: {first:?}");
            assert!(first
                .reference
                .as_deref()
                .unwrap()
                .starts_with("prompt #1 @"));
        }
        let assistant = hits(&cfg, q, Some(Role::Assistant), 0, 1);
        assert_eq!(assistant[0].match_field, "assistant");
        assert!(assistant[0].snippet.contains("500ms"));
    }
}
