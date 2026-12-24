use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, SourceConfig};
use engram::extract::est_tokens;
use engram::recall::{project_brief, project_context, show_at, SearchOptions};
use serde_json::json;
use std::{fs, path::Path};
use tempfile::TempDir;

type Session<'a> = (&'a str, &'a [(&'a str, &'a str)]);

fn archive(rows: &[Session<'_>]) -> (TempDir, Config, SearchOptions) {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    for (i, (id, messages)) in rows.iter().enumerate() {
        let start = 1_796_083_200 + i * 600;
        let mut lines = vec![json!({"type":"session_meta","timestamp":start,
            "payload":{"session_id":id,"cwd":"/example/efficiency"}})
        .to_string()];
        for (j, (role, text)) in messages.iter().enumerate() {
            lines.push(
                json!({"type":"response_item","timestamp":start+j+1,
                "payload":{"type":"message","role":role,"content":text}})
                .to_string(),
            );
        }
        fs::write(
            src.join(format!("rollout-{id}.jsonl")),
            lines.join("\n") + "\n",
        )
        .unwrap();
    }
    let cfg = Config {
        kb_root: dir.path().join("kb").to_string_lossy().into_owned(),
        sources_only: true,
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: src.to_string_lossy().into_owned(),
        }],
        ..Config::default()
    };
    let build = run_build(&cfg, Path::new(&cfg.kb_root), &BuildOptions::default()).unwrap();
    assert_eq!(build.sessions_total, rows.len());
    let opts = SearchOptions {
        cwd: Some("/example/efficiency".to_owned()),
        limit: 4,
        ..SearchOptions::default()
    };
    (dir, cfg, opts)
}

#[test]
fn repeated_evidence_is_shared_without_erasing_speakers_or_opposing_decisions() {
    let request = "请核对 AtlasCache 默认设置。";
    let answer = "最终决定，AtlasCache 默认手动开启。";
    let messages = [("user", request), ("assistant", answer)];
    let (_dir, cfg, opts) = archive(&[
        ("first", &messages),
        ("second", &messages),
        ("echo", &[("user", answer), ("assistant", "已复核。")]),
        ("correction", &[("user", "改一下，AtlasCache 默认关闭。")]),
    ]);
    let root = Path::new(&cfg.kb_root);
    let standard = project_context(&cfg, root, &opts, 1800).unwrap();
    let brief = project_brief(&cfg, root, &opts, 1800).unwrap();
    for mut ids in [standard.source_ids(), brief.source_ids()] {
        ids.sort_unstable();
        assert_eq!(ids, ["codex:correction", "codex:echo", "codex:second"]);
    }
    assert!(standard.render(1800).contains("重复摘录另见 codex:first"));
    for body in [standard.render(1800), brief.render(1800)] {
        assert_eq!(body.matches(request).count(), 1, "{body}");
        assert!(body.contains("默认关闭"), "{body}");
        assert_eq!(body.matches(answer).count(), 2, "{body}");
    }
}

#[test]
fn only_rendered_evidence_contributes_to_source_accounting() {
    let (_dir, cfg, opts) = archive(&[(
        "small",
        &[
            ("user", "请复核 AtlasCache。"),
            ("assistant", "最终决定，AtlasCache 默认开启。"),
        ],
    )]);
    let root = Path::new(&cfg.kb_root);
    for budget in [1, 25, 60, 90, 155, 400] {
        let context = project_context(&cfg, root, &opts, budget).unwrap();
        let brief = project_brief(&cfg, root, &opts, budget).unwrap();
        for (ids, body) in [
            (context.source_ids(), context.render(budget)),
            (brief.source_ids(), brief.render(budget)),
        ] {
            assert!(est_tokens(&body) <= budget, "{body}");
            assert!(ids.len() <= 1);
            assert_eq!(ids.contains(&"codex:small"), body.contains("- "), "{body}");
        }
    }
}

#[test]
fn shared_truncated_prefixes_are_not_proof_of_equal_evidence() {
    let common = "背景说明".repeat(160);
    let a = format!("{common}只允许手动开启。");
    let b = format!("{common}只允许自动开启。");
    let (_dir, cfg, opts) = archive(&[("a", &[("user", &a)]), ("b", &[("user", &b)])]);
    let root = Path::new(&cfg.kb_root);
    let context = project_context(&cfg, root, &opts, 1600).unwrap();
    let brief = project_brief(&cfg, root, &opts, 1600).unwrap();
    for mut ids in [context.source_ids(), brief.source_ids()] {
        ids.sort_unstable();
        assert_eq!(ids, ["codex:a", "codex:b"]);
    }
}

#[test]
fn a_tight_budget_spends_more_on_the_relevant_correction_than_on_unrelated_history() {
    let update = "改一下，AtlasCache 在用户已经显式选择了离线模式的情况下需要继续等待网络恢复且必须经过二次人工确认后才允许重新连接。";
    let (_dir, cfg, mut opts) = archive(&[(
        "switch",
        &[
            ("user", update),
            ("assistant", "已核对。"),
            ("user", "改一下，LogStream 默认启用。"),
        ],
    )]);
    opts.query = "AtlasCache".to_owned();
    let root = Path::new(&cfg.kb_root);
    let budget = 180;
    let standard = project_context(&cfg, root, &opts, budget).unwrap();
    let brief = project_brief(&cfg, root, &opts, budget).unwrap();
    for body in [standard.render(budget), brief.render(budget)] {
        assert!(est_tokens(&body) <= budget);
        assert!(body.contains(update), "{body}");
    }
    let json = serde_json::to_value(brief).unwrap();
    let item = &json["items"][0];
    let opened = show_at(
        root,
        "codex:switch",
        &item["reference"].as_str().unwrap().parse().unwrap(),
        600,
    )
    .unwrap()
    .unwrap();
    assert!(opened.contains(update));
}

#[test]
fn an_unrelated_revision_does_not_crowd_out_the_requested_decision() {
    let (_dir, cfg, mut opts) = archive(&[(
        "switch",
        &[
            ("user", "复核之前的选择。"),
            ("assistant", "最终决定，AtlasCache 采用异步写入。"),
            ("user", "改一下，LogStream 发送前应先压缩并且清理空行。"),
            ("assistant", "已核对。"),
            ("user", "改一下，SqliteIndex 使用后台刷新。"),
        ],
    )]);
    opts.query = "AtlasCache".to_owned();
    let root = Path::new(&cfg.kb_root);
    let body = project_context(&cfg, root, &opts, 115).unwrap().render(115);
    assert!(body.contains("采用异步写入"), "{body}");
}

#[test]
fn a_small_excerpt_keeps_the_matched_text_and_its_original_reference() {
    let padding = "等待编译完成，继续记录。".repeat(80);
    let answer = format!("{padding}AtlasBatch 延迟写回后清空。{padding}");
    let (_dir, cfg, mut opts) =
        archive(&[("mid", &[("user", "复核实现。"), ("assistant", &answer)])]);
    opts.query = "AtlasBatch".into();
    let root = Path::new(&cfg.kb_root);
    let budget = 180;
    let context = project_context(&cfg, root, &opts, budget).unwrap();
    let brief = project_brief(&cfg, root, &opts, budget).unwrap();
    for body in [context.render(budget), brief.render(budget)] {
        assert!(est_tokens(&body) <= budget, "{body}");
        assert!(body.contains("AtlasBatch 延迟写回后清空"), "{body}");
    }
    let data = serde_json::to_value(brief).unwrap();
    let reference = data["items"][0]["reference"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let opened = show_at(root, "codex:mid", &reference, 500)
        .unwrap()
        .unwrap();
    assert!(opened.contains("AtlasBatch 延迟写回后清空"));
}

#[test]
fn successive_corrections_keep_the_last_value_until_the_next_task() {
    let (_dir, cfg, mut opts) = archive(&[(
        "chain",
        &[
            ("user", "请优化 MangoRefresh 的刷新周期。"),
            ("assistant", "最终决定，MangoRefresh 的刷新周期采用 500ms。"),
            ("user", "将这里的刷新周期改为 250ms。"),
            ("assistant", "已改成 250ms。"),
            ("user", "不对，改为 100ms。"),
            ("assistant", "确认更新为 100ms。"),
            ("user", "另一个任务，检查 OtherClock 的宽度。"),
            ("assistant", "宽度为 11。"),
            ("user", "改为 777。"),
        ],
    )]);
    let root = Path::new(&cfg.kb_root);
    for suffix in ["", " 的刷新周期"] {
        opts.query = format!("MangoRefresh{suffix}");
        let brief = project_brief(&cfg, root, &opts, 240).unwrap();
        for text in [
            project_context(&cfg, root, &opts, 90).unwrap().render(90),
            brief.render(240),
        ] {
            let first = text.lines().find(|line| line.starts_with("- ")).unwrap();
            assert!(first.contains("100ms"), "{text}");
            assert!(!text.contains("777"), "{text}");
        }
        let json = serde_json::to_value(brief).unwrap();
        assert!(json["items"][0]["reference"]
            .as_str()
            .unwrap()
            .starts_with("prompt #2 @"));
        for question in ["改成了多少", "改成了什么"] {
            opts.query = format!("我后来把 MangoRefresh{suffix} {question}？");
            let hits = engram::recall::run_search(&cfg, root, &opts).unwrap().0;
            assert!(hits[0].snippet.contains("100ms"), "{}", hits[0].snippet);
            assert!(hits[0]
                .reference
                .as_deref()
                .unwrap()
                .starts_with("prompt #2 @"));
        }
    }
}

#[test]
fn corrections_do_not_cross_parameters_of_the_same_request() {
    let (_dir, cfg, mut opts) = archive(&[(
        "two",
        &[
            ("user", "请检查 TangoRead 的刷新周期和请求超时。"),
            ("assistant", "刷新周期采用 500ms，请求超时为 5s。"),
            ("user", "将请求超时改为 8s。"),
            ("assistant", "已更新。"),
        ],
    )]);
    let root = Path::new(&cfg.kb_root);
    for (field, corrected) in [("刷新周期", false), ("请求超时", true)] {
        opts.query = format!("TangoRead 的{field}");
        for text in [
            project_context(&cfg, root, &opts, 140).unwrap().render(140),
            project_brief(&cfg, root, &opts, 240).unwrap().render(240),
        ] {
            assert_eq!(text.contains("8s"), corrected, "{text}");
        }
        for suffix in ["改成了多少", "改成了什么"] {
            opts.query = format!("我后来把 TangoRead 的{field}{suffix}？");
            let hits = engram::recall::run_search(&cfg, root, &opts).unwrap().0;
            assert_eq!(
                hits[0].snippet.contains("8s"),
                corrected,
                "{}",
                hits[0].snippet
            );
        }
    }
}

#[test]
fn small_remaining_budget_checks_the_actual_cost_of_the_next_answer() {
    let prompt = "AtlasX 的测试情况？";
    let (_dir, cfg, mut opts) = archive(&[
        (
            "b",
            &[("user", prompt), ("assistant", "有一个失败，不能发布。")],
        ),
        ("a", &[("user", prompt), ("assistant", "已通过。")]),
    ]);
    opts.query = "AtlasX".into();
    let root = Path::new(&cfg.kb_root);
    for budget in [130, 135] {
        let report = project_context(&cfg, root, &opts, budget).unwrap();
        let text = report.render(budget);
        assert!(
            text.contains("已通过") && text.contains("不能发布"),
            "{text}"
        );
        assert!(est_tokens(&text) <= budget);
        assert_eq!(report.source_ids().len(), 2);
        assert!(serde_json::to_value(report)
            .unwrap()
            .get("partial")
            .is_none());
    }
    let report = project_context(&cfg, root, &opts, 85).unwrap();
    let text = report.render(85);
    assert!(text.contains("未显示"), "{text}");
    assert_eq!(report.source_ids(), ["codex:a"]);
    let data = serde_json::to_value(report).unwrap();
    assert_eq!(data["partial"], true);
    assert!(data.get("folded_sources").is_none());
}

#[test]
fn a_duplicate_that_fits_only_as_a_note_is_not_a_missing_answer() {
    let messages = [("user", "AtlasX 的测试情况？"), ("assistant", "已通过。")];
    let (_dir, cfg, mut opts) = archive(&[("b", &messages), ("a", &messages)]);
    opts.query = "AtlasX".into();
    let root = Path::new(&cfg.kb_root);
    let report = project_context(&cfg, root, &opts, 90).unwrap();
    let text = report.render(90);
    assert!(text.contains("重复摘录另见 codex:b"), "{text}");
    assert_eq!(report.source_ids(), ["codex:a"]);
    assert!(serde_json::to_value(report)
        .unwrap()
        .get("partial")
        .is_none());
}

fn long_match() -> (TempDir, Config, SearchOptions, String) {
    let padding = "等待编译完成，继续记录。".repeat(80);
    let answer = format!("{padding}AtlasBatch 延迟写回后清空。{padding}");
    let (dir, cfg, mut opts) =
        archive(&[("mid", &[("user", "复核实现。"), ("assistant", &answer)])]);
    opts.query = "AtlasBatch".into();
    (dir, cfg, opts, answer)
}

#[test]
fn final_context_budget_does_not_clip_the_matching_symbol() {
    let (_dir, cfg, opts, _) = long_match();
    let root = Path::new(&cfg.kb_root);
    for budget in [55, 58, 60, 68] {
        let report = project_context(&cfg, root, &opts, budget).unwrap();
        let text = report.render(budget);
        assert!(est_tokens(&text) <= budget);
        assert!(text.contains("AtlasBatch"), "{text}");
    }
}

#[test]
fn final_brief_budget_keeps_the_whole_symbol_and_reanchors_the_quote() {
    let (_dir, cfg, opts, answer) = long_match();
    let root = Path::new(&cfg.kb_root);
    for budget in [65, 66, 68] {
        let report = project_brief(&cfg, root, &opts, budget).unwrap();
        let text = report.render(budget);
        assert!(est_tokens(&text) <= budget);
        assert!(text.contains("AtlasBatch"), "{text}");
        let data = serde_json::to_value(report).unwrap();
        let item = &data["items"][0];
        let quote = item["text"].as_str().unwrap();
        let offset = answer[..answer.find(quote).unwrap()].chars().count();
        let at = item["reference"].as_str().unwrap();
        assert!(
            at.starts_with(&format!("assistant #0 @ char {offset}~")),
            "{at}"
        );
        let opened = show_at(root, "codex:mid", &at.parse().unwrap(), 500)
            .unwrap()
            .unwrap();
        assert!(opened.contains(quote));
    }
}

#[test]
fn partial_duplicate_with_distinct_answer_is_not_a_folded_source() {
    let long_id = "b".repeat(120);
    let prompt = "AtlasX 的测试情况？";
    let (_dir, cfg, mut opts) = archive(&[
        (
            &long_id,
            &[("user", prompt), ("assistant", "有一个失败，不能发布。")],
        ),
        ("a", &[("user", prompt), ("assistant", "已通过。")]),
    ]);
    opts.query = "AtlasX".into();
    let root = Path::new(&cfg.kb_root);
    let report = project_context(&cfg, root, &opts, 135).unwrap();
    let text = report.render(135);
    assert!(!text.contains("重复摘录"), "{text}");
    assert!(
        text.contains("未显示") || text.contains("不能发布"),
        "{text}"
    );
    assert!(est_tokens(&text) <= 135);
    let report = serde_json::to_value(report).unwrap();
    assert!(report.get("folded_sources").is_none());
    assert_eq!(report["partial"], true);
    assert!(project_context(&cfg, root, &opts, 220)
        .unwrap()
        .render(220)
        .contains("不能发布"));
}

#[test]
fn ascii_match_uses_token_budget_instead_of_character_count() {
    let answer=format!("AtlasCache uses the local retention window of 750ms unless the user explicitly sets override to true. {}", "Neutral text in this example. ".repeat(20));
    let (_dir, cfg, mut opts) = archive(&[(
        "english",
        &[
            ("user", "Check the config value."),
            ("assistant", &answer),
            ("user", "Start the unrelated task."),
            ("assistant", "All done."),
        ],
    )]);
    opts.query = "AtlasCache".into();
    let root = Path::new(&cfg.kb_root);
    for text in [
        project_context(&cfg, root, &opts, 180).unwrap().render(180),
        project_brief(&cfg, root, &opts, 180).unwrap().render(180),
    ] {
        assert!(
            text.contains("750ms unless the user explicitly sets override to true"),
            "{text}"
        );
        assert!(est_tokens(&text) <= 180);
    }
}

#[test]
fn field_context_ranks_the_latest_linked_value_above_partial_matches() {
    let (_dir, cfg, mut opts) = archive(&[(
        "check",
        &[
            ("user", "请检查 ThetaRead 的 timeout/retry。"),
            ("assistant", "已检查。"),
            ("user", "将 timeout 改为 8s。"),
            ("assistant", "已改成 8s。"),
            ("user", "不对，改为 9s。"),
            ("assistant", "改为 9s。"),
            ("user", "把 retry 改为 3。"),
            ("assistant", "已调整为 3。"),
        ],
    )]);
    let root = Path::new(&cfg.kb_root);
    for (q, latest, other) in [
        ("ThetaRead timeout", "9s", "改为 3"),
        ("ThetaRead 的 timeout", "9s", "改为 3"),
        ("timeout", "9s", "改为 3"),
        ("ThetaRead 的 retry", "改为 3", "9s"),
        ("ThetaRead的retry", "改为 3", "9s"),
    ] {
        opts.query = q.into();
        for budget in [100, 110, 120] {
            let text = project_context(&cfg, root, &opts, budget)
                .unwrap()
                .render(budget);
            let first = text.lines().find(|s| s.starts_with("- ")).unwrap();
            assert!(
                first.contains(latest) && !text.contains(other),
                "{q}: {text}"
            );
            assert!(est_tokens(&text) <= budget);
        }
    }
}

#[test]
fn field_context_filters_assistant_decisions_with_their_owning_prompt() {
    let (_dir, cfg, mut opts) = archive(&[(
        "check",
        &[
            ("user", "请检查 ThetaRead 的 timeout/retry。"),
            ("assistant", "已检查。"),
            ("user", "将 timeout 改为 8s。"),
            ("assistant", "已更新 timeout 为 8s。"),
            ("user", "把 retry 改为 3。"),
            ("assistant", "最终决定更新为 3。完成了热更新验证。"),
        ],
    )]);
    let root = Path::new(&cfg.kb_root);
    for (q, keep, reject) in [
        ("ThetaRead 的 timeout", "已更新 timeout 为 8s", "更新为 3"),
        ("ThetaRead retry", "最终决定更新为 3", "8s"),
    ] {
        opts.query = q.into();
        let text = project_context(&cfg, root, &opts, 300).unwrap().render(300);
        assert!(text.contains(keep) && !text.contains(reject), "{q}: {text}");
        let brief = project_brief(&cfg, root, &opts, 300).unwrap().render(300);
        assert!(!brief.contains(reject), "{q}: {brief}");
    }
    opts.query = "ThetaRead".into();
    let all = project_context(&cfg, root, &opts, 300).unwrap().render(300);
    assert!(all.contains("更新为 3") && all.contains("8s"), "{all}");
    opts.query = "热更新验证".into();
    let direct = project_context(&cfg, root, &opts, 300).unwrap().render(300);
    assert!(direct.contains("热更新验证"), "{direct}");
}

#[test]
fn field_context_preserves_camel_case_corrections_in_both_views() {
    let (_dir, cfg, mut opts) = archive(&[(
        "check",
        &[
            ("user", "请检查 ThetaRead 的 readTimeout。"),
            ("assistant", "已检查。"),
            ("user", "将 readTimeout 改为 8s。"),
            ("assistant", "收到。"),
            ("user", "不对，改为 9s。"),
        ],
    )]);
    let root = Path::new(&cfg.kb_root);
    for q in [
        "ThetaRead 的 readTimeout",
        "ThetaRead 的 readTimeout?",
        "ThetaRead 的 readTimeout？",
    ] {
        opts.query = q.into();
        for text in [
            project_context(&cfg, root, &opts, 300).unwrap().render(300),
            project_brief(&cfg, root, &opts, 300).unwrap().render(300),
        ] {
            assert!(text.contains("9s") && text.contains("8s"), "{text}");
        }
    }
}

#[test]
fn field_context_preserves_match_when_also_the_latest_request() {
    let prompt = "请在更新前核对该项的旧值再查看 AtlasBatch";
    let (_dir, cfg, mut opts) = archive(&[("a", &[("user", prompt), ("assistant", "好的。")])]);
    let root = Path::new(&cfg.kb_root);
    opts.query = "AtlasBatch".into();
    for budget in [55, 58, 59, 60] {
        let text = project_context(&cfg, root, &opts, budget)
            .unwrap()
            .render(budget);
        assert!(
            text.contains("AtlasBatch") && est_tokens(&text) <= budget,
            "{text}"
        );
    }
    for budget in [65, 66, 67] {
        let brief = project_brief(&cfg, root, &opts, budget).unwrap();
        let text = brief.render(budget);
        assert!(
            text.contains("AtlasBatch") && est_tokens(&text) <= budget,
            "{text}"
        );
        let data = serde_json::to_value(brief).unwrap();
        let item = &data["items"][0];
        let quote = item["text"].as_str().unwrap();
        let at = item["reference"].as_str().unwrap();
        let offset = prompt[..prompt.find(quote).unwrap()].chars().count();
        assert!(
            at.starts_with(&format!("prompt #0 @ char {offset}~")),
            "{at}"
        );
        assert!(show_at(root, "codex:a", &at.parse().unwrap(), 200)
            .unwrap()
            .unwrap()
            .contains(quote));
    }
}

#[test]
fn field_context_retains_literal_reply_even_when_the_request_also_matches() {
    let (_dir, cfg, mut opts) = archive(&[(
        "heat",
        &[
            ("user", "请检查 ThetaRead 的 timeout/retry（热更新验证）。"),
            ("assistant", "已检查。"),
            ("user", "把 retry 改为 3。"),
            ("assistant", "最终决定更新为 3。完成了热更新验证。"),
        ],
    )]);
    let root = Path::new(&cfg.kb_root);
    for (q, keep) in [
        ("热更新验证", true),
        ("热更新验证？", true),
        ("热更新验证?", true),
        ("timeout", false),
        ("timeout？", false),
    ] {
        opts.query = q.into();
        for text in [
            project_context(&cfg, root, &opts, 300).unwrap().render(300),
            project_brief(&cfg, root, &opts, 300).unwrap().render(300),
        ] {
            assert_eq!(text.contains("完成了热更新验证"), keep, "{q}: {text}");
        }
    }
}

#[test]
fn field_context_does_not_promote_identifier_fragments_without_a_separator() {
    let (_dir, cfg, mut opts) = archive(&[(
        "limit",
        &[
            ("user", "请检查 LimitRead max-tokens。"),
            ("assistant", "收到。"),
            ("user", "将 max-tokens 改为 8s。"),
            ("assistant", "已更新 max-tokens 为 8s。"),
            ("user", "改为 9s。"),
        ],
    )]);
    let root = Path::new(&cfg.kb_root);
    for (q, keep) in [
        ("LimitRead max", false),
        ("max", false),
        ("LimitRead", true),
        ("LimitRead max-tokens", true),
    ] {
        opts.query = q.into();
        let text = project_context(&cfg, root, &opts, 300).unwrap().render(300);
        assert!(text.contains("LimitRead"), "{q}: {text}");
        for val in ["8s", "9s"] {
            assert_eq!(text.contains(val), keep, "{q}: {text}");
        }
    }
}
