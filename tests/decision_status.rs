use engram::config::Config;
use engram::mcp::handle_rpc_checked;
use serde_json::{json, Value};
use std::fs;
use std::process::Command;
use tempfile::TempDir;

const TOPIC: &str = "CedarLaunch";
const CWD: &str = "/work/cedar";
const CHECK: &str = "请核对启动行为。";

fn cli(dir: &TempDir, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_engram"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .args(["--config", "config.json"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?} {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn archive(rows: &[(&str, u64, &str, &str)]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    let config = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
        "sources":[{"agent":"codex","root":src}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
    fs::write(dir.path().join("config.json"), config.to_string()).unwrap();
    for &(id, offset, prompt, reply) in rows {
        let start = 1_796_083_200 + offset;
        let meta = json!({"type":"session_meta","timestamp":start,
            "payload":{"session_id":id,"cwd":CWD}});
        let user = json!({"type":"response_item","timestamp":start+1,
            "payload":{"type":"message","role":"user","content":prompt}});
        let answer = json!({"type":"response_item","timestamp":start+2,
            "payload":{"type":"message","role":"assistant","phase":"final_answer","content":reply}});
        fs::write(
            src.join(format!("rollout-{id}.jsonl")),
            format!("{meta}\n{user}\n{answer}\n"),
        )
        .unwrap();
    }
    cli(&dir, &["build", "--json"]);
    dir
}

fn evidence<'a>(report: &'a Value, item: &'a Value) -> impl Iterator<Item = &'a Value> {
    let events = report["events"].as_array().unwrap();
    item["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|index| &events[index.as_u64().unwrap() as usize])
}

fn status(dir: &TempDir, options: &[&str]) -> Value {
    let mut args = vec!["decisions", TOPIC, "--cwd", CWD, "--status", "--json"];
    args.extend_from_slice(options);
    let report: Value = serde_json::from_str(&cli(dir, &args)).unwrap();
    for item in report["items"].as_array().unwrap() {
        assert!(!item["evidence"].as_array().unwrap().is_empty(), "{item}");
        for event in evidence(&report, item) {
            assert!(
                event["reference"].as_str().unwrap().contains('~'),
                "{event}"
            );
        }
    }
    report
}

fn assert_history(report: &Value, state: &str, expected: &[&str]) {
    assert!(
        report["items"].as_array().unwrap().iter().any(|item| {
            item["status"] == state
                && item["evidence"].as_array().unwrap().len() == expected.len()
                && evidence(report, item)
                    .zip(expected)
                    .all(|(event, quote)| event["text"].as_str().unwrap().contains(quote))
        }),
        "missing {state} {expected:?} in {report}"
    );
}

#[test]
fn separates_completion_from_verification_and_reopens_the_original_evidence() {
    // Lexical order deliberately runs counter to the history.
    let dir = archive(&[
        ("z-open", 0, CHECK, "CedarLaunch 真机重启尚未验证。"),
        (
            "m-patch",
            10,
            CHECK,
            "已实现 CedarLaunch 真机重启。已实现 CedarLaunch 安全回退。",
        ),
        ("a-verify", 20, CHECK, "CedarLaunch 真机重启验证通过。"),
        (
            "choice",
            30,
            CHECK,
            "最终决定，CedarLaunch 断线重连采用串行队列。",
        ),
    ]);
    let report = status(&dir, &[]);
    assert_history(
        &report,
        "verified",
        &[
            "真机重启尚未验证",
            "已实现 CedarLaunch 真机重启",
            "真机重启验证通过",
        ],
    );
    assert_history(&report, "reported_done", &["已实现 CedarLaunch 安全回退"]);
    assert_history(&report, "decided", &["断线重连采用串行队列"]);
    let text = cli(&dir, &["decisions", TOPIC, "--cwd", CWD, "--status"]);
    let cfg = Config::load(Some(&dir.path().join("config.json"))).unwrap();
    let reply = handle_rpc_checked(
        &cfg,
        &dir.path().join("kb"),
        "tools/call",
        &json!({"name":"engram_decisions","arguments":{"query":TOPIC,"cwd":CWD,"status":true}}),
    )
    .unwrap();
    assert_eq!(
        text.trim_end(),
        reply["content"][0]["text"].as_str().unwrap().trim_end()
    );
    let event = report["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "verification")
        .unwrap();
    let id = event["session_id"].as_str().unwrap();
    let at = event["reference"].as_str().unwrap();
    assert_eq!(id, "codex:a-verify");
    assert!(text.contains(id) && text.contains(at), "{text}");
    let opened = cli(&dir, &["show", id, "--at", at]);
    assert!(
        opened.contains("已校验") && opened.contains("真机重启验证通过"),
        "{opened}"
    );
}

#[test]
fn a_user_reversal_does_not_inherit_the_previous_choice_or_its_verification() {
    let dir = archive(&[
        (
            "initial",
            0,
            CHECK,
            "最终决定，CedarLaunch 自动启动默认开启。",
        ),
        ("test", 10, CHECK, "CedarLaunch 自动启动验证通过。"),
        (
            "change",
            20,
            "撤回之前的决定，CedarLaunch 自动启动改为默认关闭。",
            "收到。",
        ),
    ]);
    let report = status(&dir, &[]);
    assert_history(
        &report,
        "changed",
        &[
            "自动启动默认开启",
            "自动启动验证通过",
            "自动启动改为默认关闭",
        ],
    );
    assert_eq!(report["items"].as_array().unwrap().len(), 1, "{report}");
}

#[test]
fn reflection_keeps_the_reversal_with_its_sources_and_distinguishes_saved_memory() {
    let dir = archive(&[
        (
            "initial",
            0,
            CHECK,
            "最终决定，CedarLaunch 自动启动默认开启。",
        ),
        ("test", 10, CHECK, "CedarLaunch 自动启动验证通过。"),
        (
            "change",
            20,
            "撤回之前的决定，CedarLaunch 自动启动改为默认关闭。",
            "收到。",
        ),
        (
            "device",
            30,
            CHECK,
            "CedarLaunch 真机重启尚未验证。CedarLaunch 模拟器重启验证通过。",
        ),
        ("unrelated", 40, CHECK, "最终决定，OtherPanel 默认开启。"),
    ]);
    cli(
        &dir,
        &[
            "memory",
            "--cwd",
            CWD,
            "add",
            "autostart",
            "CedarLaunch 自动启动默认开启。",
            "--kind",
            "rule",
        ],
    );
    let memory = || cli(&dir, &["memory", "--cwd", CWD, "list"]);
    let original = memory();
    let text = cli(
        &dir,
        &[
            "recall",
            TOPIC,
            "--intent",
            "reflect",
            "--cwd",
            CWD,
            "--measure",
        ],
    );
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["intent"], "reflect");
    let text = body["text"].as_str().unwrap();
    for expected in [
        "更正前",
        "用户修正",
        "自动启动改为默认关闭",
        "真机重启尚未验证",
        "模拟器重启验证通过",
        "记忆",
        "取值不一致",
        "codex:change",
        "codex:initial",
        "codex:device",
    ] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    assert!(
        !text.contains("OtherPanel") && !text.contains("自动启动验证通过"),
        "{text}"
    );
    assert_eq!(body["usage"]["sessions"], 3, "{body}");
    let cfg = Config::load(Some(&dir.path().join("config.json"))).unwrap();
    let rpc = handle_rpc_checked(&cfg, &dir.path().join("kb"), "tools/call",
        &json!({"name":"engram_recall","arguments":{"cwd":CWD,"intent":"reflect","query":TOPIC,"measure":true}})).unwrap();
    assert_eq!(rpc["content"][0]["text"], text);
    assert_eq!(rpc["_meta"]["engram"], body["usage"]);
    for event in status(&dir, &[])["events"].as_array().unwrap() {
        let id = event["session_id"].as_str().unwrap();
        if id != "codex:test" {
            let reference = event["reference"].as_str().unwrap();
            assert!(text.contains(reference), "{text}");
            let opened = cli(&dir, &["show", id, "--at", reference]);
            assert!(opened.contains("已校验") && opened.contains(event["text"].as_str().unwrap()));
        }
    }
    assert_eq!(original, memory());
}

#[test]
fn reflection_cannot_use_an_old_check_for_a_later_implementation() {
    let dir = archive(&[
        ("old", 0, CHECK, "CedarLaunch 真机重启验证通过。"),
        ("new", 10, CHECK, "已修复 CedarLaunch 真机重启。"),
    ]);
    assert_history(
        &status(&dir, &[]),
        "reported_done",
        &["真机重启验证通过", "已修复 CedarLaunch 真机重启"],
    );
    let text = cli(
        &dir,
        &["recall", TOPIC, "--intent", "reflect", "--cwd", CWD],
    );
    assert!(
        text.contains("已报告实施") && text.contains("codex:new"),
        "{text}"
    );
    assert!(
        !text.contains("codex:old") && !text.contains("重启验证通过"),
        "{text}"
    );
}

#[test]
fn reflection_explains_its_session_limit_instead_of_claiming_all_history() {
    let rows: Vec<_> = (0..9).map(|i| (format!("patch-{i}"), i * 10)).collect();
    let entries: Vec<_> = rows
        .iter()
        .map(|(id, n)| (id.as_str(), *n, CHECK, "已修复 CedarLaunch 真机重启。"))
        .collect();
    let dir = archive(&entries);
    let text = cli(
        &dir,
        &["recall", TOPIC, "--intent", "reflect", "--cwd", CWD],
    );
    assert!(
        text.contains("8 个候选会话") && text.contains("--deep") && text.contains("已修复"),
        "{text}"
    );
}

#[test]
fn reflection_does_not_resolve_tied_timestamps_or_clip_opposing_evidence() {
    let dir = archive(&[
        ("initial", 10, CHECK, "CedarLaunch 真机重启尚未验证。"),
        ("pass", 10, CHECK, "CedarLaunch 真机重启验证通过。"),
    ]);
    for budget in [1, 21, 80, 160, 600] {
        let report = cli(
            &dir,
            &[
                "recall",
                TOPIC,
                "--intent",
                "reflect",
                "--cwd",
                CWD,
                "--measure",
                "--max-tokens",
                &budget.to_string(),
            ],
        );
        let body: Value = serde_json::from_str(&report).unwrap();
        let text = body["text"].as_str().unwrap();
        assert!(
            !text.is_empty() && engram::extract::est_tokens(text) <= budget,
            "{text}"
        );
        let open = text.contains("尚未验证");
        let closed = text.contains("真机重启验证通过");
        assert_eq!(open, closed, "{text}");
        assert_eq!(body["usage"]["sessions"], if open { 2 } else { 0 });
        if budget == 600 {
            assert!(open && text.contains("状态不确定"), "{text}");
            assert!(!text.contains("更正前"), "{text}");
        }
    }
}

#[test]
fn same_turn_checks_stay_distinct_and_a_later_failure_reopens_one_check() {
    let dir = archive(&[
        ("first", 0, CHECK, "CedarLaunch 真机重启尚未验证。CedarLaunch 模拟器重启尚未验证。CedarLaunch 冷启动验证通过。"),
        ("later", 10, CHECK, "CedarLaunch 模拟器重启验证通过。CedarLaunch 冷启动验证失败。"),
    ]);
    let report = status(&dir, &[]);
    assert_history(&report, "pending", &["真机重启尚未验证"]);
    assert_history(
        &report,
        "verified",
        &["模拟器重启尚未验证", "模拟器重启验证通过"],
    );
    assert_history(&report, "pending", &["冷启动验证通过", "冷启动验证失败"]);

    let partial = status(&dir, &["--max-tokens", "240"]);
    assert_eq!(partial["truncated"], true, "{partial}");
    assert!(
        !partial["items"].as_array().unwrap().is_empty(),
        "{partial}"
    );
    // Reindexed citations must still recover the entire original chain,
    // including a later failure that changed a previously successful check.
    for kept in partial["items"].as_array().unwrap() {
        assert!(
            report["items"].as_array().unwrap().iter().any(|full| {
                kept["status"] == full["status"]
                    && evidence(&partial, kept).eq(evidence(&report, full))
            }),
            "{partial}"
        );
    }
    let tiny = status(&dir, &["--max-tokens", "1"]);
    assert_eq!(tiny["truncated"], true);
    assert_eq!(tiny["items"], json!([]));
    assert_eq!(tiny["events"], json!([]));
}

#[test]
fn a_user_report_can_reopen_a_check_and_generic_success_cannot_close_deployment() {
    let dir = archive(&[
        (
            "old",
            0,
            CHECK,
            "CedarLaunch 真机重启验证通过。CedarLaunch 部署尚未验证。",
        ),
        ("fail", 10, "CedarLaunch 的真机重启验证失败。", "收到。"),
        ("check", 20, CHECK, "CedarLaunch 测试通过。"),
    ]);
    let report = status(&dir, &[]);
    assert_history(
        &report,
        "pending",
        &["真机重启验证通过", "真机重启验证失败"],
    );
    assert_history(&report, "pending", &["部署尚未验证"]);
    assert_history(&report, "verified", &["测试通过"]);
}

#[test]
fn explicit_check_in_the_prompt_can_link_a_short_reply_but_not_another_device() {
    let dir = archive(&[
        ("old", 0, CHECK, "CedarLaunch 真机重启尚未验证。"),
        (
            "reply",
            10,
            "CedarLaunch 真机重启验证了吗？",
            "真机重启验证通过。模拟器音频验证通过。",
        ),
    ]);
    let report: Value = serde_json::from_str(&cli(
        &dir,
        &[
            "decisions",
            "CedarLaunch 现在怎么样了？",
            "--status",
            "--cwd",
            CWD,
            "--json",
        ],
    ))
    .unwrap();
    assert_history(
        &report,
        "verified",
        &["真机重启尚未验证", "真机重启验证通过"],
    );
    assert!(!report.to_string().contains("模拟器"));
}

#[test]
fn contradictory_values_do_not_prove_that_a_correction_was_verified() {
    let dir = archive(&[
        (
            "change",
            0,
            "把 CedarLaunch 自动启动改为默认关闭。",
            "已收到。",
        ),
        ("test", 10, CHECK, "CedarLaunch 自动启动默认开启验证通过。"),
    ]);
    assert_history(
        &status(&dir, &[]),
        "uncertain",
        &["改为默认关闭", "默认开启验证通过"],
    );
}

#[test]
fn conversational_action_ranks_topic_hits_without_admitting_other_topics() {
    let dir = archive(&[
        ("guide1", 50, "CedarLaunch 说明。", "CedarLaunch 介绍。"),
        ("guide2", 40, "CedarLaunch 用法。", "CedarLaunch 说明。"),
        ("guide3", 30, "CedarLaunch 指南。", "CedarLaunch 操作。"),
        ("guide4", 20, "CedarLaunch 帮助。", "CedarLaunch 简介。"),
        (
            "patch",
            10,
            "上次修改了 CedarLaunch 的哪些地方？",
            "修改说明见运行手册。",
        ),
        (
            "other",
            60,
            "另一个项目修改过吗？",
            "已修改 NimbusApp 的启动行为。",
        ),
    ]);
    let trace = |query| {
        let report: Value = serde_json::from_str(&cli(
            &dir,
            &["decisions", query, "--cwd", CWD, "--limit", "3", "--json"],
        ))
        .unwrap();
        report["events"].to_string()
    };
    assert!(!trace(TOPIC).contains("codex:patch"));
    let result = trace("CedarLaunch 后来做了哪些修改？");
    assert!(!result.contains("NimbusApp"), "{result}");
    assert!(result.contains("codex:patch"), "{result}");
}

#[test]
fn another_named_component_cannot_inherit_a_check_in_the_same_sentence() {
    let dir = archive(&[(
        "checks",0,CHECK,
        "CedarLaunch 真机验证失败，OtherTheme 真机验证通过。CedarLaunch 登录测试通过，CedarLaunch 注销尚未验证。",
    )]);
    for extra in [&[][..], &["--status"][..]] {
        let text = cli(
            &dir,
            &[&["decisions", TOPIC, "--cwd", CWD, "--json"][..], extra].concat(),
        );
        assert!(!text.contains("OtherTheme"), "{text}");
        for phrase in ["真机验证失败", "登录测试通过", "注销尚未验证"] {
            assert!(text.contains(phrase), "{text}");
        }
    }
}

#[test]
fn five_pending_checks_from_a_single_turn_remain_separate() {
    let body = (1..=5)
        .map(|i| format!("CedarLaunch 节点{i}尚未验证。"))
        .collect::<String>();
    let dir = archive(&[("checks", 0, CHECK, &body)]);
    let report = status(&dir, &[]);
    assert_eq!(report["items"].as_array().unwrap().len(), 5);
    assert_eq!(report["truncated"], false);
}

#[test]
fn equal_or_missing_times_across_sessions_cannot_establish_verification() {
    let dir = archive(&[
        ("a-open", 0, CHECK, "CedarLaunch 真机重启尚未验证。"),
        ("z-verify", 0, CHECK, "CedarLaunch 真机重启验证通过。"),
    ]);
    let uncertain = || {
        let report = status(&dir, &[]);
        assert_eq!(report["uncertain_order"], true);
        let items = report["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{report}");
        assert_eq!(items[0]["status"], "uncertain", "{report}");
        assert_eq!(items[0]["evidence"].as_array().unwrap().len(), 2);
    };
    uncertain();
    let db = rusqlite::Connection::open(dir.path().join("kb/_system/engram.db")).unwrap();
    db.execute(
        "UPDATE source_records SET timeline_json=json_set(timeline_json, '$[1].ts', null)
         WHERE canonical_id='codex:z-verify'",
        [],
    )
    .unwrap();
    drop(db);
    uncertain();
}

#[test]
fn source_limits_are_independent_of_pages_and_retrying_the_current_position() {
    let messages = (0..65)
        .map(|i| format!("CedarLaunch 模块{i}启动验证通过。"))
        .collect::<String>();
    let dir = archive(&[("limits", 0, CHECK, &messages)]);
    let first = status(&dir, &["--max-tokens", "600"]);
    let cursor = first["next_cursor"].as_str().unwrap();
    assert_eq!(first["page"]["total_evidence"], 64);
    assert_eq!(first["page"]["source_partial"], true);
    assert_eq!(first["truncated"], true);
    let tiny = status(&dir, &["--max-tokens", "1", "--cursor", cursor]);
    assert!(tiny.get("next_cursor").is_none());
    assert_eq!(tiny["page"]["shown_evidence"], 0);
    assert_eq!(
        tiny["page"]["remaining_evidence"],
        first["page"]["remaining_evidence"]
    );
    assert_eq!(tiny["page"]["source_partial"], true);
    let budget = first["page"]["next_page_tokens"].as_u64().unwrap();
    assert_eq!(tiny["page"]["suggested_max_tokens"], budget);
    assert!(tiny["page"].get("next_page_tokens").is_none());
    let rest = status(
        &dir,
        &["--max-tokens", &budget.to_string(), "--cursor", cursor],
    );
    assert_eq!(
        rest["page"]["shown_evidence"],
        first["page"]["remaining_evidence"]
    );
    assert_eq!(rest["page"]["remaining_evidence"], 0);
    assert_eq!(rest["page"]["remaining_items"], 0);
    assert_eq!(rest["page"]["source_partial"], true);
    assert!(rest["page"].get("suggested_max_tokens").is_none());
    assert!(rest["page"].get("next_page_tokens").is_none());
    assert!(rest["truncated"] == true && rest.get("next_cursor").is_none());
    assert!(rest.get("min_tokens").is_none());
    for page in [&first, &rest] {
        assert!(page["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["status"] == "uncertain"));
    }
    let text = cli(
        &dir,
        &[
            "decisions",
            TOPIC,
            "--cwd",
            CWD,
            "--status",
            "--max-tokens",
            "600",
        ],
    );
    assert!(text.contains("来源不完整") && text.contains(cursor));
}

#[test]
fn a_large_status_report_can_fit_from_the_next_cursor_only() {
    let batch = |start: usize| {
        (start..start + 48)
            .map(|i| format!("CedarLaunch 模块{i}离线启动和自动恢复后重新打开窗口并刷新任务列表的行为验证通过。"))
            .collect::<String>()
    };
    let dir = archive(&[
        ("alpha", 0, CHECK, &batch(0)),
        ("beta", 10, CHECK, &batch(48)),
        ("gamma", 20, CHECK, &batch(96)),
        ("delta", 30, CHECK, &batch(144)),
    ]);
    let small = status(&dir, &["--max-tokens", "600"]);
    assert_eq!(small["page"]["total_evidence"], 192);
    assert_eq!(small["page"]["source_partial"], false);
    assert!(small["page"].get("suggested_max_tokens").is_none());
    assert!(small["page"].get("next_page_tokens").is_none());
    let middle = status(&dir, &["--max-tokens", "6000"]);
    let cli_only = middle["page"]["next_page_tokens"].as_u64().unwrap();
    assert!((6_001..=12_000).contains(&cli_only));
    let text = cli(
        &dir,
        &[
            "decisions",
            TOPIC,
            "--cwd",
            CWD,
            "--status",
            "--max-tokens",
            "6000",
        ],
    );
    assert!(text.contains(&format!("--max-tokens {cli_only}（仅 CLI）")));
    assert!(text.contains("MCP 请逐页续查"));

    let first = status(&dir, &["--max-tokens", "12000"]);
    assert!(first["page"].get("suggested_max_tokens").is_none());
    let budget = first["page"]["next_page_tokens"].as_u64().unwrap();
    assert!((1..=12_000).contains(&budget));
    let cursor = first["next_cursor"].as_str().unwrap();
    let tail = status(
        &dir,
        &["--max-tokens", &budget.to_string(), "--cursor", cursor],
    );
    assert_eq!(tail["truncated"], false);
    assert_eq!(
        tail["page"]["shown_evidence"],
        first["page"]["remaining_evidence"]
    );
}

#[test]
fn partial_archives_do_not_look_complete_just_because_the_last_page_fits() {
    let dir = archive(&[("partial", 0, CHECK, "CedarLaunch 自动启动验证通过。")]);
    let db = rusqlite::Connection::open(dir.path().join("kb/_system/engram.db")).unwrap();
    for (clipped, unsupported) in [(0, 0), (1, 0), (0, 1)] {
        db.execute(
            "UPDATE source_records SET truncated_messages=?1, unsupported_messages=?2",
            [clipped, unsupported],
        )
        .unwrap();
        let partial = clipped + unsupported != 0;
        let args = &["decisions", TOPIC, "--cwd", CWD][..];
        let timeline: Value =
            serde_json::from_str(&cli(&dir, &[args, &["--json"]].concat())).unwrap();
        let state = status(&dir, &[]);
        let missing = [args, &["--kind", "pending"]].concat();
        let empty: Value =
            serde_json::from_str(&cli(&dir, &[&missing[..], &["--json"]].concat())).unwrap();
        assert_eq!(
            empty["page"]["available_by_kind"],
            json!({"verification": 1})
        );
        assert_eq!(empty["events"], json!([]));
        let text = cli(&dir, &missing);
        assert_eq!(text.contains("来源不完整"), partial);
        assert!(text.contains("验证记录 1") && !text.contains("自动启动"));
        let both = [&missing[..], &["--kind", "verification"]].concat();
        let mixed: Value =
            serde_json::from_str(&cli(&dir, &[&both[..], &["--json"]].concat())).unwrap();
        assert_eq!(
            mixed["page"]["total_by_kind"],
            json!({"verification":1,"pending":0})
        );
        assert_eq!(mixed["events"], timeline["events"]);
        let text = cli(&dir, &both);
        assert_eq!(text.contains("来源不完整"), partial);
        assert!(text.contains("未提取到") && text.contains("待核实") && text.contains("自动启动"));
        let overview: Value =
            serde_json::from_str(&cli(&dir, &[args, &["--overview", "--json"]].concat())).unwrap();
        assert_eq!(overview["overview"]["source_partial"], partial);
        assert_eq!(overview["overview"]["total_by_kind"]["verification"], 1);
        let text = cli(&dir, &[args, &["--overview"]].concat());
        assert_eq!(text.contains("来源不完整"), partial);
        assert!(!text.contains("自动启动"));
        let budget = (overview["overview"]["full_tokens"].as_u64().unwrap() - 1).to_string();
        let compact = [args, &["--overview", "--max-tokens", &budget]].concat();
        let short: Value =
            serde_json::from_str(&cli(&dir, &[&compact[..], &["--json"]].concat())).unwrap();
        assert_eq!(short["overview"], overview["overview"]);
        assert_eq!(short["truncated"], partial);
        assert!(short.get("min_tokens").is_none());
        let text = cli(&dir, &compact);
        assert_eq!(text.contains("来源不完整"), partial);
        assert!(text.contains("验证记录 1") && !text.contains("--kind verification"));
        let daily = [args, &["--overview", "--by-day"]].concat();
        let days: Value =
            serde_json::from_str(&cli(&dir, &[&daily[..], &["--json"]].concat())).unwrap();
        assert_eq!(days["overview"]["source_partial"], partial);
        assert_eq!(days["truncated"], partial);
        assert_eq!(days["overview"]["by_day"][0]["count"], 1);
        let budget = (days["overview"]["full_tokens"].as_u64().unwrap() - 1).to_string();
        let compact = cli(&dir, &[&daily[..], &["--max-tokens", &budget]].concat());
        assert_eq!(compact.contains("来源不完整"), partial);
        assert!(compact.contains("现状未核实") && !compact.contains("自动启动"));
        for page in [&timeline, &state, &empty, &mixed] {
            assert_eq!(page["truncated"], partial);
            assert_eq!(page["page"]["source_partial"], partial);
            assert_eq!(page["page"]["remaining_evidence"], 0);
            assert!(page.get("next_cursor").is_none() && page.get("min_tokens").is_none());
        }
        assert_eq!(
            state["items"][0]["status"],
            if partial { "uncertain" } else { "verified" }
        );
        assert_eq!(cli(&dir, args).contains("来源不完整"), partial);
    }
    let inbox: Value =
        serde_json::from_str(&cli(&dir, &["inbox", "--cwd", CWD, "--json"])).unwrap();
    assert!(inbox.get("page").is_none());
}
