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

#[test]
fn natural_questions_rank_the_named_subject_and_actual_answer_before_chatter() {
    let (_root, cfg) = archive(&[
        ("release", PROJECT, "发包", "Maple v4.12.3 已正式发布。"),
        (
            "definition",
            PROJECT,
            "简介",
            "桦树（MapleKit）负责校验上传文件的格式。",
        ),
        (
            "features",
            PROJECT,
            "功能表",
            "扫描检查，可以识别重复、过期和残缺的条目。",
        ),
        ("policy", PROJECT, "Orchid 平台先不处理。", "收到"),
        ("copies", PROJECT, "旧文件", "12 份导出副本已移入回收站。"),
        (
            "noise",
            PROJECT,
            "你们支持哪个平台？",
            "新项目 MapleKit 的进展。扫描检查遗漏的问题已修复。之前保留的导出副本无需处理。",
        ),
        (
            "wrong",
            PROJECT,
            "Maple 最后发布了吗？",
            "Maple v4.12.30 已正式发布。",
        ),
        (
            "other",
            "/demo/jasper-other",
            "Orchid 现在启动。",
            "Maple v4.12.3 已撤回。",
        ),
    ]);
    for (q, id, phrase) in [
        (
            "Maple 4.12.3 最后发布了吗？",
            "release",
            "4.12.3 已正式发布",
        ),
        ("新项目 MapleKit 是做什么的？", "definition", "负责校验"),
        ("扫描检查能发现哪些问题？", "features", "识别重复"),
        ("我之前对 Orchid 支持有什么要求？", "policy", "先不处理"),
        ("之前保留的导出副本有多少，怎么处理了？", "copies", "12 份"),
    ] {
        let page = hits(&cfg, q, None, 0, 10);
        assert_eq!(page[0].id, id, "{q}: {page:?}");
        assert!(page[0].snippet.contains(phrase), "{q}");
        let opened = show_at(
            Path::new(&cfg.kb_root),
            &page[0].canonical_id,
            &page[0].reference.as_ref().unwrap().parse().unwrap(),
            240,
        )
        .unwrap()
        .unwrap();
        assert!(opened.contains(phrase), "{q}: {opened}");
        for (i, h) in page.iter().enumerate() {
            assert_eq!(hits(&cfg, q, None, i, 1)[0].id, h.id);
        }
    }
}

#[test]
fn natural_status_prefers_a_later_reversal_over_success_and_ignores_plans() {
    let (_root, cfg) = archive(&[
        (
            "success",
            PROJECT,
            "Nova 3.5.1 最后发布了吗？",
            "Nova v3.5.1 已正式发布。",
        ),
        ("reversal", PROJECT, "确认", "更正，Nova 3.5.1 已撤回。"),
        ("future", PROJECT, "确认", "下一步计划重新发布 Nova 3.5.1。"),
        ("unrelated", PROJECT, "确认", "NovaNext 3.5.1 已正式发布。"),
    ]);
    let query = "Nova 3.5.1 最后发布了吗？";
    let page = hits(&cfg, query, None, 0, 10);
    assert_eq!(page[0].id, "reversal", "{page:?}");
    assert!(page[0].snippet.contains("已撤回"));
    assert_eq!(
        hits(&cfg, query, Some(Role::Prompt), 0, 1)[0].match_field,
        "prompt"
    );
    assert_eq!(
        hits(&cfg, "Nova v3.5.1 已正式发布", None, 0, 1)[0].id,
        "success"
    );
}

#[test]
fn natural_status_checks_the_actual_turn_and_version_not_the_session_end() {
    let (root, cfg) = archive(&[
        ("old", PROJECT, "确认", "Nimbus 6.2.1 已经上线。"),
        ("corrected", PROJECT, "确认", "Nimbus 6.2.1 尚未上线。"),
        ("candidate", PROJECT, "确认", "Nimbus 6.2.1-rc.1 已上线。"),
        ("patch", PROJECT, "确认", "Nimbus 6.2.1.5 已上线。"),
        (
            "other_action",
            PROJECT,
            "确认",
            "Nimbus 6.2.1 已完成归档，其他项目已上线。",
        ),
    ]);
    let path = root.path().join("rollout-old.jsonl");
    let later = json!({"type":"response_item","timestamp":1765100000,
        "payload":{"type":"message","role":"assistant","phase":"final_answer","content":"已完成其他任务。"}});
    fs::write(
        &path,
        format!("{}{later}\n", fs::read_to_string(&path).unwrap()),
    )
    .unwrap();
    run_build(&cfg, Path::new(&cfg.kb_root), &BuildOptions::default()).unwrap();
    for q in ["Nimbus 6.2.1 上线了没？", "Nimbus 6.2.1 现在上线了吗？"] {
        let page = hits(&cfg, q, None, 0, 1);
        assert_eq!(page[0].id, "corrected", "{q} {page:?}");
    }
}

#[test]
fn natural_capability_prefers_a_description_over_an_audit_note() {
    let (_root, cfg) = archive(&[
        (
            "usage",
            PROJECT,
            "简介",
            "扫描检查，识别重复、过期和残缺的条目。",
        ),
        ("audit", PROJECT, "复查", "扫描检查 | 发现遗漏。"),
    ]);
    assert_eq!(
        hits(&cfg, "扫描检查可以识别什么风险？", None, 0, 1)[0].id,
        "usage"
    );
}

#[test]
fn natural_requirement_does_not_promote_a_repeated_question_or_a_quoted_answer() {
    let (_root, cfg) = archive(&[
        ("policy", PROJECT, "Orchid 暂缓，等下次评估。", "好的"),
        (
            "repeat",
            PROJECT,
            "我之前对 Orchid 支持有什么要求",
            "Orchid 必须马上启用。",
        ),
    ]);
    let q = "我之前对 Orchid 支持有什么要求";
    for role in [None, Some(Role::Prompt)] {
        let page = hits(&cfg, q, role, 0, 2);
        assert_eq!(page[0].id, "policy");
        assert!(page[0].snippet.contains("暂缓"));
    }
}

#[test]
fn check_questions_match_the_result_without_requiring_the_same_connective() {
    for (query, expected, decoy) in [
        (
            "晨雾的构建通过了吗",
            "晨雾构建失败，仍需排查。",
            "晨雾的构建通过了吗？",
        ),
        (
            "晨雾构建通过了吗？",
            "晨雾的构建已通过。",
            "如果晨雾的构建失败，请告知。",
        ),
        (
            "Harbor 的测试通过了吗",
            "Harbor 测试未通过。",
            "Harbor 模拟器测试通过。",
        ),
        (
            "Harbor 的编译通过了吗？",
            "Harbor 的编译成功。",
            "Harbor 的编译失败后尝试清理缓存。",
        ),
    ] {
        let (_root, cfg) = archive(&[
            ("actual", PROJECT, "检查结果", expected),
            ("echo", PROJECT, "确认", decoy),
            (
                "neighbour",
                PROJECT,
                "确认",
                "晨雾构建记录已保存，其他项目构建通过。",
            ),
        ]);
        let results = hits(&cfg, query, None, 0, 5);
        assert_eq!(results[0].id, "actual", "{query}: {results:?}");
        assert!(results[0].snippet.contains(expected));
        assert_eq!(hits(&cfg, query, None, 0, 1)[0].id, "actual");
    }
}

#[test]
fn natural_status_binds_the_predicate_to_its_subject_not_a_neighbour() {
    let cases = [
        ("Fjord 4.7.2，已撤回。", "new"),
        ("原计划推迟，Fjord 4.7.2 已正式发布。", "new"),
        ("Fjord 4.7.2 已回滚，下一步重新测试。", "new"),
        ("Fjord 4.7.2 尚未发布，旧版已发布。", "new"),
        ("Fjord 4.7.2 待 FjordKit 已发布后上线。", "old"),
        ("Fjord 4.7.2 | FjordKit 已发布", "old"),
        ("Fjord 4.7.2，FjordKit 已发布。", "old"),
        ("Fjord 4.7.2 的说明文档已发布。", "old"),
        ("Fjord 4.7.2 已发布吗？", "old"),
        ("如果 Fjord 4.7.2 已发布，请告知。", "old"),
        ("Fjord 4.7.2 发布失败。", "new"),
        ("Fjord 4.7.2 已经撤回。", "new"),
        ("Fjord 4.7.2 已全部回滚。", "new"),
        ("Fjord 4.7.2 已经撤销。", "new"),
        ("假设 Fjord 4.7.2 已发布，请检查。", "old"),
        ("等 Fjord 4.7.2 已发布后，再确认。", "old"),
    ];
    let mut mismatches = Vec::new();
    for (line, want) in cases {
        let (_root, cfg) = archive(&[
            ("old", PROJECT, "核对", "Fjord v4.7.2 已发布。"),
            ("new", PROJECT, "更新", line),
        ]);
        let page = hits(&cfg, "Fjord 4.7.2 最后发布了吗？", None, 0, 2);
        if page[0].id != want {
            mismatches.push(line);
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:?}");
}

#[test]
fn natural_status_does_not_borrow_a_version_suffix_or_unrelated_action() {
    for (query, old, new) in [
        (
            "4.7.2 最后发布了吗？",
            "4.7.2 尚未发布。",
            "1.4.7.2 已发布。",
        ),
        ("Fjord 通过了吗？", "Fjord 已通过。", "Fjord 已下架。"),
    ] {
        let (_root, cfg) = archive(&[("old", PROJECT, "核对", old), ("new", PROJECT, "更新", new)]);
        assert_eq!(hits(&cfg, query, None, 0, 2)[0].id, "old", "{query}");
    }
}
