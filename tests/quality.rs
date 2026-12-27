//! Retrieval quality is measured against specific evidence, not just a workspace hit.
use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, GateConfig, SourceConfig};
use engram::extract::est_tokens;
use engram::mcp::{handle_rpc, handle_rpc_checked};
use engram::model::SearchHit;
use engram::recall::{run_search, SearchOptions};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

const START: u64 = 1_796_083_200;

fn session(src: &Path, id: &str, cwd: &str, turns: &[(&str, &str)]) {
    phased_session(
        src,
        id,
        cwd,
        turns.iter().map(|&(role, text)| (role, None, text)),
    );
}

fn phased_session<'a>(
    src: &Path,
    id: &str,
    cwd: &str,
    turns: impl IntoIterator<Item = (&'a str, Option<&'a str>, &'a str)>,
) {
    let mut lines = vec![json!({"type":"session_meta","timestamp":START,
        "payload":{"session_id":id,"cwd":cwd}})
    .to_string()];
    for (i, (role, phase, text)) in turns.into_iter().enumerate() {
        let mut payload = json!({"type":"message","role":role,"content":text});
        if let Some(phase) = phase {
            payload["phase"] = json!(phase);
        }
        lines.push(
            json!({"type":"response_item","timestamp":START+i as u64+1,
            "payload":payload})
            .to_string(),
        );
    }
    fs::write(
        src.join(format!("rollout-{id}.jsonl")),
        lines.join("\n") + "\n",
    )
    .unwrap();
}

struct Archive {
    dir: TempDir,
    cfg: Config,
}

impl Archive {
    fn build(seed: impl FnOnce(&Path)) -> Self {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("sessions");
        fs::create_dir(&src).unwrap();
        seed(&src);
        let kb = dir.path().join("kb");
        let cfg = Config {
            kb_root: kb.to_string_lossy().into_owned(),
            sources_only: true,
            sources: vec![SourceConfig {
                agent: "codex".into(),
                root: src.to_string_lossy().into_owned(),
            }],
            gate: GateConfig {
                min_sessions: 1,
                min_compression: 0.0,
                min_payoff: 0.0,
                ..GateConfig::default()
            },
            ..Config::default()
        };
        cfg.save(Some(&dir.path().join("config.json"))).unwrap();
        let build = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
        assert_eq!(build.files_failed, 0, "{:?}", build.warnings);
        assert_eq!(build.gate.status, "active");
        Self { dir, cfg }
    }

    fn search(&self, cwd: &str, query: &str) -> Vec<SearchHit> {
        let opts = SearchOptions {
            query: query.into(),
            cwd: Some(cwd.into()),
            ..SearchOptions::default()
        };
        run_search(&self.cfg, Path::new(&self.cfg.kb_root), &opts)
            .unwrap()
            .0
    }

    fn invoke(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.dir.path())
            .arg("--config")
            .arg(self.dir.path().join("config.json"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn cli(&self, args: &[&str]) -> String {
        let text = self.invoke(&[args, &["--max-tokens", "1200"]].concat());
        assert!(est_tokens(text.trim_end()) <= 1200);
        text
    }

    fn cli_json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.invoke(&[args, &["--json"]].concat())).unwrap()
    }

    fn mcp(&self, name: &str, args: Value) -> String {
        let result = handle_rpc(
            &self.cfg,
            Path::new(&self.cfg.kb_root),
            "tools/call",
            &json!({"name":name,"arguments":args}),
        )
        .unwrap();
        assert_ne!(result["isError"], true, "{result}");
        result["content"][0]["text"].as_str().unwrap().to_owned()
    }

    fn context(&self, cwd: &str, query: &str) -> String {
        let text = self.mcp(
            "engram_context",
            json!({"cwd":cwd,"query":query,"max_tokens":1200}),
        );
        assert!(est_tokens(&text) <= 1200);
        text
    }
}

#[test]
fn bilingual_queries_rank_both_concepts_ahead_of_six_partial_matches() {
    let cases = [
        (
            "reader",
            "登录态 崩溃",
            "auth crash",
            "The auth crash occurs when restoring the last account.",
        ),
        (
            "editor",
            "检索 延迟",
            "search latency",
            "Investigate search latency in the desktop editor.",
        ),
        (
            "studio",
            "缓存 并发",
            "cache concurrency",
            "Measure cache concurrency with eight parallel workers.",
        ),
        (
            "console",
            "数据库 性能",
            "database performance",
            "Explain the database performance drop after schema changes.",
        ),
    ];
    let archive = Archive::build(|src| {
        for (name, cn, _, question) in cases {
            let cwd = format!("/example/{name}");
            let term = cn.split_whitespace().next().unwrap();
            for (i, topic) in [
                "模块介绍",
                "图标",
                "日语文案",
                "页面布局",
                "团队分工",
                "流程图",
            ]
            .iter()
            .enumerate()
            {
                session(
                    src,
                    &format!("{name}-noise-{i}"),
                    &cwd,
                    &[
                        ("user", &format!("请整理{term}的{topic}。")),
                        ("assistant", "已经整理好相应材料。"),
                    ],
                );
            }
            session(
                src,
                &format!("{name}-target"),
                &cwd,
                &[
                    ("user", question),
                    ("assistant", "Verified the change locally."),
                ],
            );
        }
    });
    for (name, cn, en, _) in cases {
        let cwd = format!("/example/{name}");
        let target = format!("codex:{name}-target");
        for query in [cn, en] {
            let hits = archive.search(&cwd, query);
            assert_eq!(
                hits.first().map(|h| &h.canonical_id),
                Some(&target),
                "{query}"
            );
        }
        let preview = archive.mcp("engram_search", json!({"cwd":cwd, "query":cn}));
        assert!(
            preview.contains(&target) && preview.contains("offset=1"),
            "{preview}"
        );
        assert!(!preview.contains("-noise-"), "{preview}");
        // Explicit limits still return the full list, in the original order.
        let report = archive.mcp("engram_search", json!({"cwd":cwd, "query":cn, "limit":6}));
        assert!(report.contains(&target), "{report}");
        let others = (0..6)
            .filter(|i| report.contains(&format!("codex:{name}-noise-{i}")))
            .count();
        assert_eq!(others, 5, "{report}");
    }
}

#[test]
fn small_pages_match_full_ranking_for_ties_and_speaker_questions() {
    let cwd = "/work/pages";
    let archive = Archive::build(|src| {
        for i in (0..73).rev() {
            let answer = if i % 7 == 0 {
                "最终决定使用 CedarQueue 日志存储。"
            } else {
                "CedarQueue 日志存储仍需检查。"
            };
            session(
                src,
                &format!("pages-{i:03}"),
                cwd,
                &[
                    ("user", "请核对 CedarQueue 日志存储。"),
                    ("assistant", answer),
                ],
            );
        }
    });
    for query in [
        "CedarQueue",
        "CedarQueue 日志存储",
        "用户问过 CedarQueue 什么？",
    ] {
        let page = |offset, limit| {
            let opts = SearchOptions {
                query: query.into(),
                cwd: Some(cwd.into()),
                offset,
                limit,
                ..SearchOptions::default()
            };
            let hits = run_search(&archive.cfg, Path::new(&archive.cfg.kb_root), &opts)
                .unwrap()
                .0;
            hits.into_iter().map(|hit| json!(hit)).collect::<Vec<_>>()
        };
        let full = page(0, 100);
        assert_eq!(full.len(), 73);
        for start in [0, 1, 7, 8, 26, 30, 31, 32, 64, 72, 73] {
            assert_eq!(page(start, 5), full[start..(start + 5).min(full.len())]);
        }
    }
}

#[test]
fn keyword_previews_continue_in_scope_without_duplicating_or_skipping_hits() {
    let cwd = "/work/notes";
    let query = "LarchPreview";
    let archive = Archive::build(|src| {
        for i in 0..7 {
            session(
                src,
                &format!("note-{i}"),
                cwd,
                &[
                    ("user", "Review LarchPreview"),
                    ("assistant", "LarchPreview is ready."),
                ],
            );
        }
        session(
            src,
            "elsewhere",
            "/work/other",
            &[("user", "Review LarchPreview")],
        );
    });
    let list = archive.cli_json(&["search", query, "--cwd", cwd]);
    let hits = list["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 6);
    let id = |i: usize| hits[i]["canonical_id"].as_str().unwrap();
    let reference = hits[0]["reference"].as_str().unwrap();
    for text in [
        archive.cli(&["search", query, "--cwd", cwd]),
        archive.mcp("engram_search", json!({"cwd":cwd,"query":query})),
        archive.mcp(
            "engram_recall",
            json!({"cwd":cwd,"query":query,"intent":"search"}),
        ),
    ] {
        assert!(text.contains(id(0)) && text.contains(reference), "{text}");
        assert!(
            text.contains("offset=1") && text.contains("--offset 1"),
            "{text}"
        );
        assert!(
            !text.contains(id(1)) && !text.contains("codex:elsewhere"),
            "{text}"
        );
    }
    for text in [
        archive.cli(&[
            "search", query, "--cwd", cwd, "--offset", "1", "--limit", "4",
        ]),
        archive.mcp(
            "engram_search",
            json!({"cwd":cwd,"query":query,"offset":1,"limit":4}),
        ),
    ] {
        assert!(
            !text.contains(id(0)) && !text.contains(id(5)) && !text.contains("codex:elsewhere"),
            "{text}"
        );
        let positions: Vec<_> = (1..5).map(|i| text.find(id(i)).unwrap()).collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{text}");
    }
    for off in [6, 7] {
        let last = archive.mcp(
            "engram_search",
            json!({"cwd":cwd,"query":query,"offset":off}),
        );
        assert!(
            !last.contains("offset=") && !last.contains("codex:elsewhere"),
            "{last}"
        );
        assert_eq!(last.contains("未命中"), off == 7, "{last}");
    }
}

#[test]
fn cross_project_literal_beats_distributed_matches_and_quotes_the_right_turn() {
    let query = "升级后保留原有文件";
    let original = "请在升级后保留原有文件和目录权限。";
    let archive = Archive::build(|src| {
        session(
            src,
            "original",
            "/work/studio",
            &[
                ("user", original),
                ("assistant", "目录是 src/bin/main.rs，版本 v2.7.4。"),
            ],
        );
        for i in 0..8 {
            session(
                src,
                &format!("partial-{i}"),
                "/work/other",
                &[
                    ("user", "升级文件，保留原有权限。"),
                    ("assistant", "升级后，请保留文件，检查原有权限。"),
                ],
            );
        }
    });
    let hits = archive.cli_json(&["search", query]);
    let hit = &hits["hits"][0];
    assert_eq!(hit["canonical_id"], "codex:original");
    assert_eq!(hit["match_field"], "prompt");
    assert_eq!(hit["snippet"], original);
    let reference = hit["reference"].as_str().unwrap();
    let preview = archive.mcp("engram_search", json!({"query":query}));
    assert!(
        preview.contains(original)
            && preview.contains(reference)
            && preview.contains("/work/studio"),
        "{preview}"
    );
    let verified = archive.mcp(
        "engram_show",
        json!({"session_id":"codex:original","at":reference}),
    );
    assert!(verified.contains(original), "{verified}");
    let scoped = archive.mcp("engram_search", json!({"cwd":"/work/other","query":query}));
    assert!(
        !scoped.contains("codex:original") && !scoped.contains(original),
        "{scoped}"
    );
}

#[test]
fn user_correction_survives_an_acknowledgment_in_cli_and_mcp() {
    let archive = Archive::build(|src| {
        session(
            src,
            "change",
            "/example/desktop",
            &[
                ("user", "桌面版的开机启动应该怎么设？"),
                (
                    "assistant",
                    "最终决定，桌面版默认开启开机启动，允许用户自行关掉。",
                ),
                ("user", "改一下，默认关闭开机启动，不要替用户打开。"),
                ("assistant", "收到，按你刚才说的办。"),
            ],
        );
    });
    for text in [
        archive.cli(&["show", "codex:change", "--mode", "conclusions"]),
        archive.cli(&["context", "开机启动", "--cwd", "/example/desktop"]),
        archive.context("/example/desktop", "开机启动"),
    ] {
        assert!(
            text.contains("默认关闭"),
            "later user instruction missing: {text}"
        );
        assert!(text.contains("codex:change"), "source missing: {text}");
    }
}

#[test]
fn early_decision_survives_six_progress_updates() {
    let archive = Archive::build(|src| {
        let mut turns = vec![
            ("user", "离线草稿保留多久？"),
            (
                "assistant",
                "最终决定，离线草稿一律保留三十天，到期后提示清理。",
            ),
            ("user", "再核对一下各个界面。"),
        ];
        turns.extend([("assistant", "正在核对界面的字号与颜色。"); 6]);
        session(src, "earlier", "/example/desktop", &turns);
    });
    for text in [
        archive.cli(&["show", "codex:earlier", "--mode", "conclusions"]),
        archive.context("/example/desktop", "离线草稿"),
    ] {
        assert!(text.contains("三十天"), "{text}");
    }
}

#[test]
fn focused_timeline_keeps_neighboring_turns_in_order() {
    let archive = Archive::build(|src| {
        session(
            src,
            "neighbors",
            "/example/desktop",
            &[
                ("user", "梳理测试过程。"),
                ("assistant", &"较早的进度记录。".repeat(450)),
                ("user", "检查 atlasanchor 的部署顺序。"),
                ("assistant", "应当先更新索引。"),
                ("user", "改一下，先校验快照。"),
                ("assistant", "好的。"),
                ("user", "再汇总工作量。"),
                ("assistant", &"后续的进度记录。".repeat(450)),
            ],
        );
    });
    let text = archive.cli(&[
        "show",
        "codex:neighbors",
        "--mode",
        "timeline",
        "--query",
        "atlasanchor",
    ]);
    let question = text
        .find("检查 atlasanchor")
        .expect("query must surface actual evidence");
    let answer = text.find("先更新索引").expect("missing neighboring answer");
    assert!(question < answer, "{text}");
}

#[test]
fn long_answer_tail_is_searchable_and_recoverable_in_budget() {
    let archive = Archive::build(|src| {
        let body = format!(
            "{}\n最终决定，使用 tailmarker 作为唯一验收标记。",
            "进度记录。".repeat(6700)
        );
        session(
            src,
            "long",
            "/example/desktop",
            &[("user", "给出完整的测试进度记录。"), ("assistant", &body)],
        );
    });
    let hits = archive.search("/example/desktop", "tailmarker");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].canonical_id, "codex:long");
    assert!(hits[0].snippet.contains("唯一验收标记"));
    let text = archive.cli(&[
        "show",
        "codex:long",
        "--mode",
        "full",
        "--query",
        "tailmarker",
    ]);
    assert!(text.contains("唯一验收标记"), "{text}");
}

#[test]
fn context_stays_within_workspace_even_when_query_has_no_hits() {
    let archive = Archive::build(|src| {
        for (id, cwd, answer) in [
            (
                "root",
                "/work/atlas",
                "最终决定，以当前工作区的文件清单为准。",
            ),
            (
                "other",
                "/training/work/atlas",
                "最终决定，以外部教程的样例清单为准。",
            ),
            (
                "sibling",
                "/work/atlas-fork",
                "最终决定，以独立分支的样例清单为准。",
            ),
        ] {
            session(
                src,
                id,
                cwd,
                &[
                    ("user", "AtlasArchiveRouter 的行为如何定义？"),
                    ("assistant", answer),
                ],
            );
        }
    });
    let cwd = "/work/atlas";
    let query = "AtlasArchiveRouter";
    let hits = archive.search(cwd, query);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].canonical_id, "codex:root");
    for text in [
        archive.cli(&["context", "--cwd", cwd]),
        archive.context(cwd, query),
    ] {
        assert!(text.contains("文件清单"), "{text}");
        assert!(
            !text.contains("样例清单")
                && !text.contains("codex:other")
                && !text.contains("codex:sibling"),
            "{text}"
        );
    }
    let missing = "nebulaglyph";
    assert!(archive.search(cwd, missing).is_empty());
    let text = archive.context(cwd, missing);
    assert!(
        !text.contains("清单") && !text.contains("codex:") && !text.contains("AtlasArchiveRouter"),
        "{text}"
    );
}

#[test]
fn context_defaults_to_current_directory_and_attributes_each_claim() {
    let archive = Archive::build(|src| {
        // Match the child process's actual working directory even if the temp root is a symlink.
        let dir = src.parent().unwrap().canonicalize().unwrap();
        let cwd = dir.to_str().unwrap().trim_start_matches(r"\\?\");
        phased_session(
            src,
            "local",
            cwd,
            [
                ("user", None, "改一下，默认关闭快速启动。"),
                (
                    "assistant",
                    Some("commentary"),
                    "已完成临时检查，正在汇总。",
                ),
                (
                    "assistant",
                    Some("final_answer"),
                    "已完成本地构建。真机回归尚未验证。",
                ),
            ],
        );
        session(
            src,
            "other",
            &format!("{cwd}-fork"),
            &[("user", "记录其他项目的进展。")],
        );
    });
    let report = archive.cli_json(&["context"]);
    let sessions = report["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{report}");
    assert_eq!(sessions[0]["session_id"], "codex:local");
    assert_eq!(sessions[0]["ordered"], true);
    let evidence = sessions[0]["evidence"].as_array().unwrap();
    for (kind, marker, role, index, phase, offset) in [
        ("user_update", "默认关闭", "prompt", 0, "unknown", 1),
        ("pending", "真机回归", "assistant", 1, "final_answer", 3),
        (
            "reported_done",
            "本地构建",
            "assistant",
            1,
            "final_answer",
            3,
        ),
    ] {
        let claim = evidence
            .iter()
            .find(|item| item["kind"] == kind)
            .unwrap_or_else(|| panic!("missing {kind} in {report}"));
        assert!(claim["text"].as_str().unwrap().contains(marker), "{claim}");
        let origin = &claim["origin"];
        assert_eq!(origin["role"], role);
        assert_eq!(origin["index"], index);
        assert_eq!(origin["phase"], phase);
        assert_eq!(origin["ts"].as_f64(), Some((START + offset) as f64));
    }
    let text = archive.invoke(&["context"]);
    assert!(
        text.contains("真机回归") && text.contains("本地构建"),
        "{text}"
    );
    assert!(
        !text.contains("临时检查") && !text.contains("codex:other"),
        "{text}"
    );
}

#[test]
fn context_rejects_invalid_mcp_parameters() {
    let archive = Archive::build(|src| {
        session(src, "args", "/work/app", &[("user", "检查构建参数。")]);
    });
    for args in [
        json!({}),
        json!({"cwd":"  "}),
        json!({"cwd":false}),
        json!({"cwd":"/work/app","query":[]}),
        json!({"cwd":"/work/app","since":"not-a-date"}),
        json!({"cwd":"/work/app","agent":1}),
        json!({"cwd":"/work/app","limit":0}),
        json!({"cwd":"/work/app","limit":9}),
        json!({"cwd":"/work/app","limit":1.5}),
        json!({"cwd":"/work/app","max_tokens":0}),
        json!({"cwd":"/work/app","max_tokens":"1"}),
        json!({"cwd":"/work/app","force_gate":"true"}),
        json!({"cwd":"/work/app","offset":1}),
    ] {
        let error = handle_rpc_checked(
            &archive.cfg,
            Path::new(&archive.cfg.kb_root),
            "tools/call",
            &json!({"name":"engram_context","arguments":args}),
        )
        .expect_err("invalid context parameters must return a JSON-RPC error");
        assert_eq!(error.code, -32602, "{args}: {error:?}");
    }
    let text = archive.mcp(
        "engram_context",
        json!({"cwd":"/work/app","limit":8,"max_tokens":6000}),
    );
    assert!(text.contains("codex:args"), "{text}");
}

#[test]
fn tiny_context_budgets_bound_text_and_preserve_valid_json() {
    let cwd = "/work/app";
    let archive = Archive::build(|src| {
        session(
            src,
            "budget",
            cwd,
            &[
                ("user", "请核对本地构建。"),
                ("assistant", &"已完成构建，继续核对测试。".repeat(120)),
            ],
        );
    });
    for budget in [1, 2, 17, 64, 180] {
        let tokens = budget.to_string();
        let args = ["context", "--cwd", cwd, "--max-tokens", &tokens];
        for text in [
            archive.invoke(&args),
            archive.mcp("engram_context", json!({"cwd":cwd,"max_tokens":budget})),
        ] {
            assert!(
                !text.is_empty() && est_tokens(&text) <= budget,
                "{budget}: {text}"
            );
            if budget == 180 {
                assert!(text.contains("核对本地构建"), "{text}");
            }
        }
        let report = archive.cli_json(&args);
        assert_eq!(report["sessions"][0]["session_id"], "codex:budget");
        let evidence = report["sessions"][0]["evidence"].as_array().unwrap();
        let used: usize = evidence
            .iter()
            .map(|item| est_tokens(item["text"].as_str().unwrap()))
            .sum();
        assert!(used <= budget, "{budget}: {report}");
        if budget == 180 {
            assert!(used > 0, "{report}");
        }
    }
}

#[test]
fn active_search_and_context_warn_until_pending_sources_are_indexed() {
    let cwd = "/work/app";
    let query = "ArchiveProbe";
    let archive = Archive::build(|src| {
        session(src, "indexed", cwd, &[("user", "检查 ArchiveProbe 索引。")]);
    });
    let status: Value = serde_json::from_str(&archive.mcp("engram_status", json!({}))).unwrap();
    assert_eq!(status["has_unindexed_changes"], false);
    let checked_at = status["gate"]["checked_at"].as_str().unwrap();
    assert!(!checked_at.is_empty());
    session(
        &archive.dir.path().join("sessions"),
        "new",
        cwd,
        &[("user", "补充 ArchiveProbe 检查。")],
    );
    for (cmd, tool, list, id) in [
        ("context", "engram_context", "sessions", "session_id"),
        ("search", "engram_search", "hits", "canonical_id"),
    ] {
        let args = [cmd, query, "--cwd", cwd];
        let report = archive.cli_json(&args);
        assert_eq!(report["has_unindexed_changes"], true, "{report}");
        assert_eq!(report["checked_at"], checked_at);
        assert_eq!(report[list].as_array().unwrap().len(), 1);
        assert_eq!(report[list][0][id], "codex:indexed");
        for text in [
            archive.cli(&args),
            archive.mcp(tool, json!({"cwd":cwd,"query":query})),
        ] {
            assert!(
                text.contains("未索引变化") && text.contains(checked_at),
                "{text}"
            );
            assert!(
                text.contains("codex:indexed") && !text.contains("codex:new"),
                "{text}"
            );
        }
    }
    archive.mcp("engram_refresh", json!({}));
    for (cmd, list) in [("context", "sessions"), ("search", "hits")] {
        let args = [cmd, query, "--cwd", cwd];
        let report = archive.cli_json(&args);
        assert_eq!(report["has_unindexed_changes"], false);
        assert_eq!(report[list].as_array().unwrap().len(), 2);
        let text = archive.cli(&args);
        assert!(
            !text.contains("未索引变化") && text.contains("codex:new"),
            "{text}"
        );
    }
}

#[test]
fn context_and_timeline_redact_repeated_credentials() {
    let cwd = "/work/app";
    let archive = Archive::build(|src| {
        session(
            src,
            "redaction",
            cwd,
            &[
                ("user", "请检查 ArchivePreview 配置 password=DemoValue88!"),
                (
                    "assistant",
                    "已完成 ArchivePreview 检查，样例值 DemoValue88! 仍需更换。",
                ),
            ],
        );
    });
    let args = ["context", "ArchivePreview", "--cwd", cwd];
    for text in [
        archive.cli(&args),
        archive.cli_json(&args).to_string(),
        archive.context(cwd, "ArchivePreview"),
        archive.cli(&["show", "codex:redaction", "--mode", "timeline"]),
    ] {
        assert!(
            text.contains("请检查 ArchivePreview") && text.contains("仍需更换"),
            "{text}"
        );
        assert!(!text.contains("DemoValue88"), "{text}");
    }
}

#[test]
fn later_user_correction_precedes_older_session_and_links_artifacts() {
    let archive = Archive::build(|src| {
        session(
            src,
            "before",
            "/repo",
            &[
                ("user", "定一下 AtlasLaunch 的默认值。"),
                ("assistant", "最终决定，AtlasLaunch 默认开启。"),
            ],
        );
        session(
            src,
            "after",
            "/repo",
            &[
                ("user", "复查 AtlasLaunch。"),
                ("assistant", "已经复查。"),
                ("user", "改一下，AtlasLaunch 默认关闭。"),
                (
                    "assistant",
                    "已提交 479612d，更新 src/launch.rs。尚未验证重启。",
                ),
            ],
        );
    });
    let result = archive.context("/repo", "AtlasLaunch");
    for phrase in [
        "codex:after",
        "codex:before",
        "默认开启",
        "默认关闭",
        "479612d",
        "src/launch.rs",
        "尚未验证重启",
    ] {
        assert!(result.contains(phrase), "{result}");
    }
    assert!(
        result.find("默认关闭") < result.find("默认开启"),
        "{result}"
    );
}

#[test]
fn context_finds_the_answer_to_an_old_question_and_ignores_internal_phases() {
    let archive = Archive::build(|src| {
        phased_session(
            src,
            "many",
            "/repo",
            [
                ("user", None, "AtlasQueueLimit 的上限是多少？"),
                ("assistant", Some("analysis"), "ignore_internal_marker"),
                ("assistant", Some("commentary"), "正在读取配置。"),
                ("assistant", Some("final_answer"), "每次最多允许三百条。"),
                ("user", None, "另外，重启完成了吗？"),
                ("assistant", Some("final_answer"), "重启正常。"),
            ],
        );
    });
    assert!(archive.search("/repo", "ignore_internal_marker").is_empty());
    let text = archive.context("/repo", "AtlasQueueLimit");
    assert!(text.contains("最多允许三百条"), "{text}");
}

#[test]
fn a_mid_answer_quote_beats_scattered_words_and_keeps_the_message_coordinate() {
    let cwd = "/projects/river";
    let quote = "备份完成之后检查目录权限";
    let before = "档案编号。".repeat(3159) + "🗺️。";
    let reply = format!(
        "{before}{quote}，不要遗漏隐藏文件。{}",
        "独立记录。".repeat(3100)
    );
    let archive = Archive::build(|src| {
        session(
            src,
            "long",
            cwd,
            &[("user", "说明一下恢复步骤"), ("assistant", &reply)],
        );
        for i in 0..12 {
            session(
                src,
                &format!("noise-{i}"),
                cwd,
                &[
                    ("user", "检查目录权限，完成备份之后通知。"),
                    ("assistant", "备份完成之后单独通知，明天检查目录权限。"),
                ],
            );
        }
        session(src, "other", "/projects/river2", &[("user", quote)]);
    });
    let hits = archive.search(cwd, quote);
    let hit = &hits[0];
    assert_eq!(hit.id, "long");
    assert_eq!(
        hit.match_location,
        Some(format!("assistant #0 @ char {}", before.chars().count()))
    );
    let at = hit.reference.as_deref().unwrap();
    let preview = archive.mcp("engram_search", json!({"query":quote,"cwd":cwd}));
    assert!(preview.contains(at) && preview.contains(quote), "{preview}");
    let opened = archive.mcp(
        "engram_show",
        json!({"session_id":hit.canonical_id,"at":at}),
    );
    assert!(opened.contains(quote), "{opened}");
    assert!(hits.iter().all(|h| h.id != "other"));
}

#[test]
fn speaker_questions_prioritize_corrections_and_final_answers_over_echoes() {
    let cwd = "/projects/book";
    let quote = "待办数据离线缓存";
    let pasted = format!(
        "原记录摘抄，{quote}设为 70 天。{}更正，图标改为蓝色。",
        "其他项目说明。".repeat(60)
    );
    let archive = Archive::build(|src| {
        phased_session(
            src,
            "echo",
            cwd,
            [
                ("user", None, "待办数据离线缓存设为 70 天。"),
                (
                    "assistant",
                    Some("commentary"),
                    "待办数据离线缓存准备修改。",
                ),
                ("user", None, "更正，待办数据离线缓存改为 10 天。"),
                (
                    "assistant",
                    Some("final_answer"),
                    "待办数据离线缓存已经调整为 10 天。",
                ),
                ("user", None, &pasted),
            ],
        )
    });
    for (q, reference) in [
        (format!("你上次说{quote}"), "assistant #1"),
        (format!("我之前对{quote}有什么要求？"), "prompt #1"),
        (format!("{quote}我后来怎么纠正的？"), "prompt #1"),
    ] {
        let result = archive.mcp("engram_recall", json!({"query":q,"cwd":cwd}));
        assert!(
            result.contains(reference)
                && result.contains("10 天")
                && result.contains("用户和助手均提到"),
            "{result}"
        );
    }
    let json = archive.cli_json(&["search", quote, "--role", "prompt", "--cwd", cwd]);
    assert_eq!(json["hits"][0]["also_in_other_role"], true);
    assert!(json["hits"][0]["snippet"]
        .as_str()
        .unwrap()
        .contains("更正"));
}

#[test]
fn an_empty_project_query_explains_scope_without_revealing_other_sessions() {
    let cwd = "/projects/demo";
    let archive = Archive::build(|src| {
        session(src, "local", cwd, &[("user", "Check CedarPreview.")]);
        session(
            src,
            "elsewhere",
            "/projects/backup",
            &[("user", "OutOfBoundsOnly private details")],
        );
        session(
            src,
            "missing",
            "",
            &[("user", "OutOfBoundsOnly private history")],
        );
    });
    let missing = archive.mcp(
        "engram_search",
        json!({"query":"OutOfBoundsOnly","cwd":"/projects/new"}),
    );
    assert!(
        missing.contains("workspace related") && missing.contains("workspace review"),
        "{missing}"
    );
    let filtered = archive.mcp(
        "engram_search",
        json!({"query":"CedarPreview","cwd":cwd,"agent":"dsh","limit":2}),
    );
    assert!(filtered.contains("筛选范围"), "{filtered}");
    let scoped = archive.cli_json(&["search", "OutOfBoundsOnly", "--cwd", cwd]);
    let hint = scoped["empty_hint"].as_str().unwrap();
    assert!(hint.contains("未归属") && !hint.contains("迁移"));
    for text in [&missing[..], &filtered, hint] {
        assert!(
            !text.contains("codex:")
                && !text.contains("private")
                && !text.contains("/projects/backup"),
            "{text}"
        );
    }
}

#[test]
fn comparison_needs_the_symbol_and_options_in_the_same_answer() {
    let cwd = "/projects/atlas";
    let query = "RiverStorage 是保存本地还是远程同步";
    let archive = Archive::build(|src| {
        session(
            src,
            "distractor",
            cwd,
            &[
                ("user", "RiverStorage 保存本地、远程同步。"),
                ("assistant", "RiverStorage 已安装。"),
                ("user", "另外一个项目呢？"),
                ("assistant", "其他模块保存本地或远程同步。"),
            ],
        );
        session(
            src,
            "answer",
            cwd,
            &[
                ("user", "存储如何设置？"),
                ("assistant", "RiverStorage 支持保存本地，也能远程同步。"),
            ],
        );
    });
    let hits = archive.search(cwd, query);
    assert_eq!(hits[0].id, "answer");
    assert!(hits[0].snippet.contains("也能远程同步"));
    let preview = archive.mcp("engram_search", json!({"query":query,"cwd":cwd}));
    assert!(preview.contains("codex:answer"));
    let page = archive.cli_json(&[
        "search", query, "--cwd", cwd, "--offset", "1", "--limit", "1",
    ]);
    assert_eq!(page["hits"][0]["id"], "distractor");
}

#[cfg(unix)]
#[test]
fn leading_double_slash_is_a_filesystem_path_in_locked_search() {
    let a = Archive::build(|src| {
        session(
            src,
            "locked",
            "/probe",
            &[("user", "Look up UriProbeMarker")],
        );
    });
    let doubled = format!("/{}", a.cfg.kb_root);
    assert!(doubled.starts_with("//"));
    let root = Path::new(&doubled);
    assert!(root.join("_system/engram.db").is_file());
    // A live WAL would select the ordinary path-based connection instead.
    assert!(!root.join("_system/engram.db-wal").exists());
    assert!(!root.join("_system/engram.db-shm").exists());
    let opts = SearchOptions {
        query: "UriProbeMarker".into(),
        ..Default::default()
    };
    let (hits, _, _) = run_search(&a.cfg, root, &opts).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].canonical_id, "codex:locked");
}

#[test]
fn broad_search_projection_starts_at_64_on_growth_and_clean_backfill() {
    let add = |src: &Path, i| {
        session(
            src,
            &format!("growth-{i}"),
            "/demo",
            &[("user", "QuartzSync 文档"), ("assistant", "已核实。")],
        );
    };
    let archive = Archive::build(|src| {
        for i in 0..63 {
            add(src, i);
        }
    });
    let root = Path::new(&archive.cfg.kb_root);
    let db = rusqlite::Connection::open(root.join("_system/engram.db")).unwrap();
    let rows = || {
        let present: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='search_projection_v1')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        present.then(|| {
            db.query_row(
                "SELECT count(*) FROM search_projection_v1 WHERE length(data)>0",
                [],
                |row| row.get::<_, usize>(0),
            )
            .unwrap()
        })
    };
    assert_eq!(rows(), None);
    let build = || run_build(&archive.cfg, root, &BuildOptions::default()).unwrap();
    assert_eq!(build().files_parsed, 0);
    assert_eq!(rows(), None);
    add(&archive.dir.path().join("sessions"), 63);
    assert_eq!(build().files_parsed, 1);
    assert_eq!(rows(), Some(64));
    let pages = || {
        let mut hits = Vec::new();
        for offset in [0, 32] {
            let opts = SearchOptions {
                query: "QuartzSync".into(),
                offset,
                limit: 32,
                ..Default::default()
            };
            hits.extend(run_search(&archive.cfg, root, &opts).unwrap().0);
        }
        assert_eq!(hits.len(), 64);
        serde_json::to_vec(&hits).unwrap()
    };
    let indexed = pages();
    db.execute_batch(
        "DROP TRIGGER engram_rank_i; DROP TRIGGER engram_rank_d;
         DROP TRIGGER engram_rank_u; DROP TABLE search_projection_v1;",
    )
    .unwrap();
    assert!(pages() == indexed);
    let backfill = build();
    assert_eq!((backfill.files_parsed, backfill.sessions_upserted), (0, 0));
    assert_eq!(rows(), Some(64));
    assert!(pages() == indexed);
}

#[test]
fn broad_search_matches_full_sessions_when_projection_would_trigger_lint() {
    let archive = Archive::build(|src| {
        session(
            src,
            "separate",
            "/demo",
            &[
                ("user", "请解释短信验证码"),
                ("assistant", "这是文档中的示例。"),
                ("user", "Model-X2027 是什么型号？"),
                ("assistant", "这是文档中的示例。"),
            ],
        );
        session(
            src,
            "folded",
            "/demo",
            &[
                ("user", "产品编号 SK-Synthetic.Part.Number.12 有什么用途？"),
                ("assistant", "这是文档中的示例。"),
            ],
        );
        for i in 0..126 {
            session(
                src,
                &format!("plain-{i}"),
                "/demo",
                &[("user", "文档示例"), ("assistant", "已核实。")],
            );
        }
    });
    let root = Path::new(&archive.cfg.kb_root);
    let db = rusqlite::Connection::open(root.join("_system/engram.db")).unwrap();
    let check = || {
        let report = engram::builder::run_lint(root).unwrap();
        assert_eq!(report.leak_count, 0, "{:?}", report.issues);
        let upgrade: Value = serde_json::from_str(&archive.invoke(&["upgrade-check"])).unwrap();
        assert_eq!(upgrade["ready"], true);
        let omitted: String = db
            .query_row(
                "SELECT group_concat(id, ',') FROM (
                    SELECT id FROM sessions JOIN search_projection_v1 USING(doc_id)
                    WHERE length(data)=0 ORDER BY id)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(omitted, "folded,separate");
        for (query, id) in [("Model-X2027", "separate"), ("Synthetic", "folded")] {
            assert!(archive
                .search("/demo", query)
                .iter()
                .any(|hit| hit.id == id));
        }
    };
    // A selective lookup reads full rows directly. Also exercise the
    // projection and its per-row fallback together on the same two pages.
    let pages = || {
        let mut hits = Vec::new();
        for offset in [0, 100] {
            let opts = SearchOptions {
                query: "文档".into(),
                offset,
                limit: 100,
                ..Default::default()
            };
            hits.extend(run_search(&archive.cfg, root, &opts).unwrap().0);
        }
        assert_eq!(hits.len(), 128);
        serde_json::to_vec(&hits).unwrap()
    };
    check();
    let fresh = pages();
    // Reproduce the same backfill a clean, pre-projection archive receives.
    db.execute_batch(
        "DROP TRIGGER engram_rank_i; DROP TRIGGER engram_rank_d;
         DROP TRIGGER engram_rank_u; DROP TABLE search_projection_v1;",
    )
    .unwrap();
    let full_rows = pages();
    assert!(fresh == full_rows);
    let build = run_build(&archive.cfg, root, &BuildOptions::default()).unwrap();
    assert_eq!((build.files_parsed, build.sessions_upserted), (0, 0));
    check();
    assert!(pages() == full_rows);
}

#[test]
fn incremental_common_words_rebuild_after_final_tags_and_keep_native_scores() -> anyhow::Result<()>
{
    // Keep the replies comparable in length so repeated title terms lift the edited rows.
    let archive = Archive::build(|src| {
        for i in 0..1600 {
            session(
                src,
                &format!("editing-{i:04}"),
                "/demo",
                &[
                    ("user", "cobalt terrace"),
                    ("assistant", "检索数据库。最终决定使用文本索引，验证通过。"),
                ],
            );
        }
    });
    let root = Path::new(&archive.cfg.kb_root);
    let src = archive.dir.path().join("sessions");
    let open = || rusqlite::Connection::open(root.join("_system/engram.db"));
    let blocks = || {
        open()?.query_row(
            "SELECT (SELECT count(DISTINCT block) FROM search_freq_v1),
                    (SELECT count(*) FROM search_bounds_v1)",
            [],
            |r| Ok((r.get::<_, usize>(0)?, r.get::<_, usize>(1)?)),
        )
    };
    assert_eq!(blocks()?, (2, 7));
    for i in [1, 1023, 1024, 1599] {
        session(
            &src,
            &format!("editing-{i:04}"),
            "/demo",
            &[
                ("user", "cobalt cobalt terrace"),
                ("assistant", "数据库。最终决定使用 SQLite 索引，验证通过。"),
            ],
        );
    }
    let built = run_build(&archive.cfg, root, &BuildOptions::default())?;
    assert_eq!((built.files_failed, built.sessions_upserted), (0, 4));
    assert_eq!(blocks()?, (2, 7));
    let pages = || -> anyhow::Result<Vec<u8>> {
        let mut v = Vec::new();
        for q in ["cobalt", "cobalt terrace", "检索数据库", "sqlite"] {
            for offset in [0, 81, 1510] {
                let hits = run_search(
                    &archive.cfg,
                    root,
                    &SearchOptions {
                        query: q.to_string(),
                        limit: 30,
                        offset,
                        ..Default::default()
                    },
                )?;
                if q == "cobalt" {
                    assert_eq!(hits.0.len(), 30);
                    if offset == 0 {
                        assert!(hits.0.iter().any(|h| h.id == "editing-1599"));
                    }
                }
                serde_json::to_writer(&mut v, &hits)?;
            }
        }
        Ok(v)
    };
    let fast = pages()?;
    open()?.execute_batch("DELETE FROM search_freq_v1; DELETE FROM search_bounds_v1; DELETE FROM search_projection_v1;")?;
    assert_eq!(blocks()?, (0, 0));
    assert!(pages()? == fast);
    Ok(())
}

#[test]
fn broad_search_bounds_restore_middle_quotes_ties_and_damaged_rows() -> anyhow::Result<()> {
    let archive = Archive::build(|src| {
        let flank = "进度记录。".repeat(2600);
        let long = format!("{flank} cobalt terrace {flank}");
        for i in 0..770 {
            let turns = if i == 71 {
                [("user", "核对长文。"), ("assistant", long.as_str())]
            } else {
                [("user", "cobalt and terrace"), ("assistant", "保留现场。")]
            };
            session(src, &format!("bound-{i:04}"), "/demo", &turns);
        }
    });
    let root = Path::new(&archive.cfg.kb_root);
    let db = rusqlite::Connection::open(root.join("_system/engram.db"))?;
    let blocks = || {
        db.query_row("SELECT count(*) FROM search_bounds_v1", [], |r| {
            r.get::<_, usize>(0)
        })
    };
    assert_eq!(blocks()?, 3);
    let samples:String=db.query_row(
        "SELECT prompts_json || conclusions_json || asst_tail_json FROM sessions WHERE id='bound-0071'",
        [],|r|r.get(0)
    )?;
    assert!(!samples.contains("cobalt terrace"));
    let page = |q: &str, offset, limit| {
        let options = SearchOptions {
            query: q.into(),
            offset,
            limit,
            ..Default::default()
        };
        run_search(&archive.cfg, root, &options).map(|x| x.0)
    };
    let read = || -> anyhow::Result<_> {
        let mut hits = Vec::new();
        for query in [
            "cobalt terrace",
            "cobalt",
            "terrace cobalt",
            "cobalt and terrace",
        ] {
            for (offset, limit) in [(0, 5), (5, 31), (36, 64), (105, 22), (128, 2), (768, 2)] {
                let rows = page(query, offset, limit)?;
                assert_eq!(rows.len(), limit, "{query} at {offset}");
                hits.extend(rows);
            }
        }
        Ok(hits)
    };
    let fast = read()?;
    assert_eq!(fast[0].id, "bound-0071");
    assert!(fast[0].snippet.contains("cobalt terrace"));
    assert!(fast[0].reference.is_some());
    let compare = || -> anyhow::Result<()> {
        let current = read()?;
        assert_eq!(current.len(), fast.len());
        for (got, want) in current.iter().zip(&fast) {
            assert_eq!(got.score.to_bits(), want.score.to_bits());
            assert_eq!(got.bm25.to_bits(), want.bm25.to_bits());
            assert_eq!(json!(got), json!(want));
        }
        Ok(())
    };
    db.execute_batch("UPDATE search_bounds_v1 SET data=zeroblob(length(data)) WHERE block=0;")?;
    compare()?;
    let artifacts: String = db.query_row(
        "SELECT artifacts_json FROM sessions WHERE id='bound-0670'",
        [],
        |r| r.get(0),
    )?;
    db.execute_batch("UPDATE sessions SET artifacts_json='broken' WHERE id='bound-0670';")?;
    assert_eq!(blocks()?, 2);
    assert!(page("cobalt", 0, 5).is_err());
    db.execute(
        "UPDATE sessions SET artifacts_json=?1 WHERE id='bound-0670'",
        [artifacts],
    )?;
    db.execute_batch(
        "DROP TRIGGER engram_bound_i; DROP TRIGGER engram_bound_d;
        DROP TRIGGER engram_bound_u; DROP TABLE search_bounds_v1;",
    )?;
    compare()?;
    assert!(blocks().is_err());
    let backfill = run_build(&archive.cfg, root, &BuildOptions::default())?;
    assert_eq!((backfill.files_parsed, backfill.sessions_upserted), (0, 0));
    assert_eq!(blocks()?, 3);
    compare()?;
    db.execute_batch("DELETE FROM search_bounds_v1; DELETE FROM search_projection_v1;")?;
    compare()?;
    Ok(())
}

#[test]
fn synonym_scores_and_later_pages_survive_primary_filtering() {
    let archive = Archive::build(|src| {
        for i in 0..240 {
            let term = match i {
                0..120 => "kubernetes",
                120..160 => "kubernetes k8s",
                _ => "k8s",
            };
            session(
                src,
                &format!("tier-{i:03}"),
                "/demo",
                &[
                    ("user", &format!("检查 {term} 集群 {i}")),
                    ("assistant", "保留现场。"),
                ],
            );
        }
    });
    let root = Path::new(&archive.cfg.kb_root);
    let read = |offset, limit, use_synonyms| {
        let options = SearchOptions {
            query: "kubernetes".into(),
            offset,
            limit,
            use_synonyms,
            ..Default::default()
        };
        run_search(&archive.cfg, root, &options).map(|r| r.0)
    };
    let pages = || {
        [(0, 100), (100, 59), (159, 2), (160, 80), (239, 2), (240, 1)]
            .into_iter()
            .map(|(start, count)| read(start, count, true).unwrap())
            .collect::<Vec<_>>()
    };
    let indexed = pages();
    assert_eq!(
        indexed.iter().map(Vec::len).collect::<Vec<_>>(),
        [100, 59, 2, 80, 1, 0]
    );
    assert_eq!((indexed[2][0].tier, indexed[2][1].tier), (3, 2));
    assert!(indexed[3].iter().all(|h| h.tier == 2));
    assert!(read(160, 1, false).unwrap().is_empty());
    let db = rusqlite::Connection::open(root.join("_system/engram.db")).unwrap();
    // A row outside the requested page still needs a full validity check
    // when its projection was invalidated by a writer.
    assert_eq!(
        db.execute(
            "UPDATE sessions SET artifacts_json='invalid' WHERE id='tier-232'",
            []
        )
        .unwrap(),
        1
    );
    assert!(read(0, 5, true).is_err());
    db.execute_batch(
        "UPDATE sessions SET artifacts_json='[]' WHERE id='tier-232';
        DELETE FROM search_projection_v1;",
    )
    .unwrap();
    for (page, original) in indexed.iter().zip(pages()) {
        assert_eq!(json!(page), json!(original));
        for (a, b) in page.iter().zip(original) {
            assert_eq!(a.bm25.to_bits(), b.bm25.to_bits());
            assert_eq!(a.score.to_bits(), b.score.to_bits());
        }
    }
}

#[test]
fn broad_search_matches_full_sessions_across_projection_damage_and_legacy_writes() {
    use engram::model::Role;

    // Cross the parallel scoring threshold. Distractors reverse the phrase.
    // Only one prompt and one assistant preview contain the exact wording.
    let archive = Archive::build(|src| {
        for i in 0..400 {
            let cwd = if i % 2 == 0 { "/atlas" } else { "/other" };
            let prompt = match i {
                0 => "QuasarLane 同步检查",
                _ if i % 3 == 0 => "缓存和并发更新 QuasarLane",
                _ if i % 4 == 1 => "定位 QuasarLane石英 模块",
                _ => "复核 QuasarLane 结果",
            };
            let answer = if i == 1 {
                "QuasarLane 同步检查？"
            } else {
                "同步检查结束后再看 QuasarLane？"
            };
            session(
                src,
                &format!("rank-{i:03}"),
                cwd,
                &[
                    ("user", &format!("{prompt} 编号 {i}")),
                    ("assistant", answer),
                ],
            );
        }
    });
    let root = Path::new(&archive.cfg.kb_root);
    let db = rusqlite::Connection::open(root.join("_system/engram.db")).unwrap();
    let count = || {
        db.query_row(
            "SELECT count(*) FROM search_projection_v1 WHERE length(data)>0",
            [],
            |r| r.get::<_, usize>(0),
        )
        .unwrap()
    };
    assert_eq!(count(), 400);
    let read = |query: &str, offset, limit, cwd: Option<&str>, role| {
        let opts = SearchOptions {
            query: query.into(),
            offset,
            limit,
            cwd: cwd.map(str::to_owned),
            role,
            ..Default::default()
        };
        let hits = run_search(&archive.cfg, root, &opts).unwrap().0;
        assert_eq!(hits.len(), limit, "{query} offset {offset}");
        hits
    };
    let compare = |a: &[SearchHit], b: &[SearchHit]| {
        assert_eq!(a.len(), b.len());
        for (left, right) in a.iter().zip(b) {
            assert_eq!(left.bm25.to_bits(), right.bm25.to_bits());
            assert_eq!(left.score.to_bits(), right.score.to_bits());
            assert_eq!(json!(left), json!(right));
        }
    };
    let collect = || {
        let mut all: Vec<_> = (0..400)
            .step_by(100)
            .flat_map(|offset| read("QuasarLane", offset, 100, None, None))
            .collect();
        assert_eq!(
            all.iter()
                .map(|h| &h.id)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            400
        );
        compare(&read("QuasarLane", 91, 17, None, None), &all[91..108]);
        let literal = read("QuasarLane 同步检查", 0, 12, None, None);
        for id in ["rank-000", "rank-001"] {
            assert!(
                literal[..2]
                    .iter()
                    .any(|h| h.id == id && h.snippet.contains("QuasarLane 同步检查")),
                "{id}"
            );
        }
        all.extend(literal);
        let mixed = read("QuasarLane石英", 2, 8, None, None);
        assert!(mixed.iter().all(|h| h.snippet.contains("QuasarLane石英")));
        all.extend(mixed);
        let filtered = read("QuasarLane 并发", 7, 15, Some("/atlas"), None);
        assert!(filtered.iter().all(|h| h.cwd == "/atlas"));
        all.extend(filtered);
        for role in [Role::Prompt, Role::Assistant] {
            let hits = read("QuasarLane", 5, 12, None, Some(role));
            assert!(hits.iter().all(|h| h.match_field == role.label()));
            all.extend(hits);
        }
        all
    };

    let indexed = collect();
    // A valid blob from another row, a truncated blob and a missing row.
    db.execute_batch(
        "UPDATE search_projection_v1 SET data=(SELECT data FROM search_projection_v1
             WHERE doc_id=(SELECT doc_id FROM sessions WHERE id='rank-003'))
         WHERE doc_id=(SELECT doc_id FROM sessions WHERE id='rank-000');
         UPDATE search_projection_v1 SET data=x'ff'
         WHERE doc_id=(SELECT doc_id FROM sessions WHERE id='rank-001');
         DELETE FROM search_projection_v1
         WHERE doc_id=(SELECT doc_id FROM sessions WHERE id='rank-004');",
    )
    .unwrap();
    assert_eq!(count(), 399);
    compare(&indexed, &collect());

    // A legacy client knows nothing of the projection. A timestamp-only
    // correction changes the recency score without changing FTS terms.
    let shift = |days: i64| {
        assert_eq!(
            db.execute(
                "UPDATE sessions SET start_ts=start_ts+?1,end_ts=end_ts+?1 WHERE id='rank-002'",
                [days * 86400]
            )
            .unwrap(),
            1
        );
    };
    shift(-30);
    assert_eq!(count(), 398);
    let changed = collect();
    let score = |hits: &[SearchHit]| hits.iter().find(|h| h.id == "rank-002").unwrap().score;
    assert!(score(&changed) < score(&indexed));

    db.execute_batch(
        "DROP TRIGGER engram_rank_i; DROP TRIGGER engram_rank_d;
         DROP TRIGGER engram_rank_u; DROP TABLE search_projection_v1;",
    )
    .unwrap();
    compare(&changed, &collect());
    shift(30);
    compare(&indexed, &collect());
    // Reads leave old archives untouched. One ordinary build can add
    // the projection without reparsing inputs or altering the ranking.
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='search_projection_v1'",
            [],
            |r| r.get::<_, usize>(0),
        )
        .unwrap(),
        0
    );
    let updated = run_build(&archive.cfg, root, &BuildOptions::default()).unwrap();
    assert_eq!(updated.files_parsed, 0);
    assert_eq!(updated.sessions_upserted, 0);
    assert_eq!(count(), 400);
    compare(&indexed, &collect());
}

#[test]
fn fresh_substring_blocks_match_a_full_database_scan_and_legacy_search() -> anyhow::Result<()> {
    let archive = Archive::build(|src| {
        for i in 0..1025 {
            let answer = if i == 1023 {
                format!(
                    "{} harbor beacon V2锚 {}",
                    "prefix. ".repeat(2000),
                    " tail.".repeat(2400)
                )
            } else {
                format!("Turn {i}: harbor, beacon")
            };
            session(
                src,
                &format!("fresh-{i:04}"),
                "/demo",
                &[
                    ("user", "harbor and beacon"),
                    ("assistant", &answer),
                    ("assistant", "a narrow \"quote\"\n船舶, archive"),
                    ("assistant", "stage 2"),
                    ("assistant", "stage 3"),
                    ("assistant", "stage 4"),
                ],
            );
        }
    });
    let root = Path::new(&archive.cfg.kb_root);
    let db = rusqlite::Connection::open(root.join("_system/engram.db"))?;
    let masks = || -> anyhow::Result<Vec<u8>> {
        let mut stmt = db.prepare(
            "SELECT s.block,s.bits,s.checksum,e.data FROM substring_blocks_v1 s
         JOIN search_short_v1 e ON s.block=e.block ORDER BY s.block",
        )?;
        let mut rows = stmt.query([])?;
        let mut bytes = vec![];
        let mut count = 0;
        while let Some(row) = rows.next()? {
            count += 1;
            bytes.extend(row.get::<_, i64>(0)?.to_le_bytes());
            for col in 1..4 {
                bytes.extend_from_slice(row.get_ref(col)?.as_blob()?);
            }
        }
        assert_eq!(count, 18);
        Ok(bytes)
    };
    let search = || -> anyhow::Result<Vec<u8>> {
        let mut out = Vec::new();
        for query in ["harbor beacon", "beacon harbor", "v2", "锚", "zz", "w1 y3"] {
            let hits = run_search(
                &archive.cfg,
                root,
                &SearchOptions {
                    query: query.into(),
                    limit: 8,
                    ..Default::default()
                },
            )?;
            if matches!(query, "v2" | "锚") {
                assert!(hits.0.iter().any(|h| h.id == "fresh-1023"), "{query}");
            }
            serde_json::to_writer(&mut out, &hits)?;
        }
        Ok(out)
    };
    let prepared = masks()?;
    let answers = search()?;
    db.execute_batch("DROP TRIGGER engram_sub_rd;")?;
    assert!(search()? == answers);
    let built = run_build(&archive.cfg, root, &BuildOptions::default())?;
    assert_eq!((built.files_parsed, built.sessions_upserted), (0, 0));
    assert!(masks()? == prepared);
    assert!(search()? == answers);
    Ok(())
}
