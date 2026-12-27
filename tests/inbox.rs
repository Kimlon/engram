use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::extract::est_tokens;
use engram::mcp::{handle_rpc_checked, RpcError};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

const CWD: &str = "/work/cedar";
const OTHER: &str = "/work/cedar-next";
const START: u64 = 1_796_083_200;
const CHECK: &str = "请核对启动行为。";

fn session(root: &Path, id: &str, cwd: &str, start: u64, prompt: &str, reply: &str) {
    let meta =
        json!({"type":"session_meta","timestamp":start,"payload":{"session_id":id,"cwd":cwd}});
    let user = json!({"type":"response_item","timestamp":start+1,
        "payload":{"type":"message","role":"user","content":prompt}});
    let progress = json!({"type":"response_item","timestamp":start+2,
        "payload":{"type":"message","role":"assistant","phase":"commentary","content":"ProgressOnly 真机连接尚未验证。"}});
    let answer = json!({"type":"response_item","timestamp":start+3,
        "payload":{"type":"message","role":"assistant","phase":"final_answer","content":reply}});
    fs::write(
        root.join(format!("codex/rollout-{id}.jsonl")),
        format!("{meta}\n{user}\n{progress}\n{answer}\n"),
    )
    .unwrap();
}

struct Archive {
    dir: TempDir,
    cfg: Config,
}

impl Archive {
    fn build(min_sessions: usize, seed: impl FnOnce(&Path)) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("codex")).unwrap();
        fs::create_dir(root.join("claude")).unwrap();
        seed(root);
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":root.join("kb"), "sources_only":true,
            "sources":[{"agent":"codex","root":root.join("codex")},
                       {"agent":"claude","root":root.join("claude")}],
            "gate":{"min_sessions":min_sessions,"min_compression":0,"min_payoff":0},
            "workspace_aliases":{"both":[CWD,OTHER]}
        }))
        .unwrap();
        cfg.save(Some(&root.join("config.json"))).unwrap();
        let build = run_build(&cfg, &root.join("kb"), &BuildOptions::default()).unwrap();
        assert_eq!(build.files_failed, 0, "{:?}", build.warnings);
        Self { dir, cfg }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.dir.path())
            .env("HOME", self.dir.path())
            .args(["--config", "config.json"])
            .args(args)
            .output()
            .unwrap()
    }

    fn cli(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn inbox(&self, extra: &[&str]) -> Value {
        let mut args = vec!["inbox", "--cwd", CWD, "--json"];
        args.extend_from_slice(extra);
        serde_json::from_str(&self.cli(&args)).unwrap()
    }

    fn mcp(&self, args: Value) -> Result<String, RpcError> {
        let reply = handle_rpc_checked(
            &self.cfg,
            &self.dir.path().join("kb"),
            "tools/call",
            &json!({"name":"engram_inbox","arguments":args}),
        )?;
        Ok(reply["content"][0]["text"].as_str().unwrap().to_owned())
    }
}

fn history(report: &Value, state: &str, expected: &[&str]) {
    let events = report["events"].as_array().unwrap();
    assert!(
        report["items"].as_array().unwrap().iter().any(|item| {
            let indices = item["evidence"].as_array().unwrap();
            item["status"] == state
                && indices.len() == expected.len()
                && indices.iter().zip(expected).all(|(i, quote)| {
                    let event = &events[i.as_u64().unwrap() as usize];
                    event["text"].as_str().unwrap().contains(quote)
                })
        }),
        "missing {state} {expected:?} in {report}"
    );
}

#[test]
fn fresh_span_index_matches_database_backfill_for_duplicate_sources() {
    let archive = Archive::build(1, |root| {
        session(root, "same", CWD, START, CHECK, "旧版仍需验证。");
        let original = root.join("codex/rollout-same.jsonl");
        fs::rename(&original, root.join("codex/rollout-duplicate.jsonl")).unwrap();
        session(
            root,
            "same",
            CWD,
            START,
            CHECK,
            &"最终决定切换到新版本。已更新启动流程，仍需验证。\n".repeat(4),
        );
    });
    let kb = archive.dir.path().join("kb");
    let read = || {
        let db = engram::db::Database::open_readonly(&kb).unwrap();
        assert_eq!(db.load_all_source_records().unwrap().len(), 2);
        let sessions = db.load_all_sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].source_path.ends_with("rollout-same.jsonl"));
        db.conn
            .query_row("SELECT checksum, spans FROM inbox_spans", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap()
    };
    let inserted = read();
    let ranges: Vec<Vec<Value>> = serde_json::from_str(&inserted.1).unwrap();
    assert!(ranges.iter().flatten().count() >= 4);
    engram::db::Database::open(&kb)
        .unwrap()
        .set_meta("inbox_spans_version", "old")
        .unwrap();
    let summary = run_build(&archive.cfg, &kb, &BuildOptions::default()).unwrap();
    assert_eq!(summary.files_parsed, 0);
    assert_eq!(read(), inserted);
    archive.cli(&["build", "--force", "--json"]);
    assert_eq!(read(), inserted);
}

#[test]
fn default_inbox_hides_verified_work_but_keeps_reopened_and_corrected_items() {
    let a = Archive::build(1, |root| {
        session(
            root,
            "open",
            CWD,
            START,
            CHECK,
            concat!(
                "CedarLaunch v1 真机重启尚未验证。CedarLaunch v1 模拟器重启尚未验证。",
                "CedarLaunch 冷启动尚未验证。最终决定，CedarLaunch 自动启动默认开启。",
                "最终决定，CedarLaunch 队列采用串行方式。"
            ),
        );
        session(
            root,
            "test",
            CWD,
            START + 10,
            "撤回之前的决定，CedarLaunch 自动启动改为默认关闭。",
            concat!(
                "CedarLaunch v1 模拟器重启验证通过。CedarLaunch v2 真机重启验证通过。",
                "CedarLaunch 冷启动验证通过。已实现 CedarLaunch 安全回退。\n",
                "> QuoteOnly 尚未验证。\n```\nFenceOnly 尚未验证。\n```"
            ),
        );
        session(
            root,
            "later",
            CWD,
            START + 20,
            CHECK,
            "CedarLaunch 冷启动验证失败。",
        );
        session(
            root,
            "outside",
            OTHER,
            START + 30,
            CHECK,
            "CedarLaunch v1 真机重启验证通过。OtherOnly 仍需回归。",
        );
    });
    let report = a.inbox(&[]);
    assert_eq!(report["items"].as_array().unwrap().len(), 4, "{report}");
    history(&report, "pending", &["v1 真机重启尚未验证"]);
    history(
        &report,
        "pending",
        &["冷启动尚未验证", "冷启动验证通过", "冷启动验证失败"],
    );
    history(
        &report,
        "changed",
        &["自动启动默认开启", "自动启动改为默认关闭"],
    );
    history(&report, "reported_done", &["已实现 CedarLaunch 安全回退"]);
    let raw = report.to_string();
    for hidden in [
        "模拟器",
        "v2 真机",
        "队列",
        "ProgressOnly",
        "QuoteOnly",
        "FenceOnly",
        "OtherOnly",
    ] {
        assert!(!raw.contains(hidden), "{hidden} leaked into {report}");
    }
    let verified = a.inbox(&["--state", "verified"]);
    history(
        &verified,
        "verified",
        &["模拟器重启尚未验证", "模拟器重启验证通过"],
    );
    history(&verified, "verified", &["v2 真机重启验证通过"]);
    assert_eq!(verified["items"].as_array().unwrap().len(), 2);
    let decided = a.inbox(&["--state", "decided"]);
    history(&decided, "decided", &["队列采用串行方式"]);
    assert_eq!(decided["items"].as_array().unwrap().len(), 1, "{decided}");
    let done = a.inbox(&["--state", "reported_done"]);
    assert_eq!(done["items"].as_array().unwrap().len(), 1);
    history(&done, "reported_done", &["安全回退"]);

    let text = a.cli(&["inbox", "--cwd", CWD]);
    assert_eq!(
        text.trim_end(),
        a.mcp(json!({"cwd":CWD})).unwrap().trim_end()
    );
    let failed = report["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["session_id"] == "codex:later")
        .unwrap();
    let at = failed["reference"].as_str().unwrap();
    assert!(text.contains("codex:later") && text.contains(at), "{text}");
    let opened = a.cli(&["show", "codex:later", "--at", at]);
    assert!(
        opened.contains("已校验") && opened.contains("冷启动验证失败"),
        "{opened}"
    );
}

#[test]
fn effective_workspace_and_filters_are_applied_before_grouping() {
    let a = Archive::build(1, |root| {
        session(
            root,
            "review",
            CWD,
            START,
            CHECK,
            "CedarLaunch 真机重启尚未验证。",
        );
        session(
            root,
            "old",
            CWD,
            1_704_067_200,
            CHECK,
            "CedarLaunch 旧版入口尚未验证。",
        );
        let user =
            json!({"type":"user","timestamp":START+10,"cwd":OTHER,"message":{"content":CHECK}});
        let test = json!({"type":"assistant","timestamp":START+11,"cwd":OTHER,
            "message":{"content":"CedarLaunch 真机重启验证通过。"}});
        fs::write(root.join("claude/test.jsonl"), format!("{user}\n{test}\n")).unwrap();
    });
    let both: Value = serde_json::from_str(&a.cli(&[
        "inbox",
        "--cwd",
        "both",
        "--since",
        "2026-01-01",
        "--json",
    ]))
    .unwrap();
    history(&both, "pending", &["真机重启尚未验证"]);
    assert_eq!(both["coverage"]["scanned_sessions"], 2);
    a.cli(&["workspace", "bind", "claude:test", "--cwd", CWD]);
    assert_eq!(a.inbox(&["--since", "2026-01-01"])["items"], json!([]));
    history(
        &a.inbox(&["--state", "verified"]),
        "verified",
        &["真机重启尚未验证", "真机重启验证通过"],
    );
    let filtered = a.inbox(&["--agent", "codex", "--since", "2026-01-01"]);
    history(&filtered, "pending", &["真机重启尚未验证"]);
    assert_eq!(filtered["coverage"]["scanned_sessions"], 1);
    assert_eq!(filtered["coverage"]["more_sessions"], false);
}

#[test]
fn contradictory_or_unordered_checks_never_close_a_task() {
    let a = Archive::build(1, |root| {
        session(
            root,
            "same-turn",
            CWD,
            START,
            CHECK,
            "CedarLaunch 断网恢复验证通过。CedarLaunch 断网恢复尚未验证。",
        );
        session(
            root,
            "unknown",
            CWD,
            START + 10,
            CHECK,
            "CedarLaunch 本地重试验证通过。",
        );
    });
    let db = rusqlite::Connection::open(a.dir.path().join("kb/_system/engram.db")).unwrap();
    db.execute(
        "UPDATE source_records SET timeline_json='[]' WHERE canonical_id='codex:unknown'",
        [],
    )
    .unwrap();
    drop(db);
    let report = a.inbox(&[]);
    history(
        &report,
        "uncertain",
        &["断网恢复验证通过", "断网恢复尚未验证"],
    );
    history(&report, "uncertain", &["本地重试验证通过"]);
    assert_eq!(a.inbox(&["--state", "verified"])["items"], json!([]));
}

#[test]
fn oversized_history_is_skipped_as_a_whole_without_hiding_a_recent_task() {
    let a = Archive::build(1, |root| {
        let long = format!(
            "OldHead 真机重启尚未验证。\n{}OldTail 缓存迁移尚未验证。",
            "normal log line.\n".repeat(8000)
        );
        assert!(long.len() > 128 * 1024);
        session(root, "long", CWD, START, CHECK, &long);
        let path = root.join("codex/rollout-long.jsonl");
        let input = fs::read_to_string(&path).unwrap();
        let next = json!({"type":"response_item","timestamp":START+4,
            "payload":{"type":"message","role":"assistant","phase":"final_answer",
                       "content":"CedarLaunch 弱网恢复尚未验证。"}});
        fs::write(path, format!("{input}{next}\n")).unwrap();
    });
    let report = a.inbox(&[]);
    assert_eq!(report["coverage"]["scanned_sessions"], 1);
    assert_eq!(report["coverage"]["limited_sessions"], 1);
    assert_eq!(report["events"].as_array().unwrap().len(), 1);
    history(&report, "pending", &["CedarLaunch 弱网恢复尚未验证"]);
}

#[test]
fn recent_window_is_separate_from_the_text_budget_and_page_cursor() {
    let a = Archive::build(1, |root| {
        for n in 0..66 {
            let answer = format!("CedarLaunch 组件{n}的多用户网络配置切换后自动重新建立同步连接并恢复缓存数据的场景尚未验证。");
            session(
                root,
                &format!("run-{n}"),
                CWD,
                START + n * 10,
                CHECK,
                &answer,
            );
        }
    });
    for (args, limit, budget) in [
        (&[][..], 24, "2000"),
        (&["--deep"][..], 64, "6000"),
        (&["--deep", "--limit", "2"][..], 2, "6000"),
    ] {
        let report = a.inbox(args);
        assert_eq!(report["coverage"]["scanned_sessions"], limit);
        assert_eq!(report["coverage"]["more_sessions"], true);
        if limit == 2 {
            history(&report, "pending", &["组件65的"]);
            history(&report, "pending", &["组件64的"]);
            assert_eq!(report["items"].as_array().unwrap().len(), 2);
        } else {
            let explicit = a.inbox(&["--limit", &limit.to_string(), "--max-tokens", budget]);
            assert_eq!(report["events"], explicit["events"]);
        }
    }
    let tiny = a.inbox(&["--max-tokens", "1"]);
    assert_eq!(tiny["items"], json!([]));
    assert!(tiny["min_tokens"].as_u64().unwrap() > 1);
    let mut report = a.inbox(&["--limit", "9", "--max-tokens", "470"]);
    let first_cursor = report["next_cursor"].as_str().unwrap().to_owned();
    // The two filters currently select the exact same items. A cursor still
    // belongs to the filter that produced it, even if no row would differ.
    let pending = a.inbox(&["--limit", "9", "--max-tokens", "470", "--state", "pending"]);
    assert_eq!(pending["events"], report["events"]);
    let pending_cursor = pending["next_cursor"].as_str().unwrap();
    assert!(!a
        .run(&[
            "inbox",
            "--cwd",
            CWD,
            "--limit",
            "9",
            "--cursor",
            pending_cursor
        ])
        .status
        .success());
    let mut sessions = BTreeSet::new();
    let mut cursors = BTreeSet::new();
    loop {
        assert_eq!(report["coverage"]["scanned_sessions"], 9);
        assert_eq!(report["coverage"]["more_sessions"], true);
        let events = report["events"].as_array().unwrap();
        assert!(!events.is_empty());
        assert_eq!(report["items"].as_array().unwrap().len(), events.len());
        for item in report["items"].as_array().unwrap() {
            let refs = item["evidence"].as_array().unwrap();
            assert_eq!(refs.len(), 1);
            let e = &events[refs[0].as_u64().unwrap() as usize];
            assert!(sessions.insert(e["session_id"].as_str().unwrap().to_owned()));
        }
        let Some(next) = report.get("next_cursor") else {
            break;
        };
        assert_eq!(report["truncated"], true);
        let token = next.as_str().unwrap();
        assert!(cursors.insert(token.to_owned()));
        report = a.inbox(&["--limit", "9", "--max-tokens", "470", "--cursor", token]);
    }
    assert!(!cursors.is_empty());
    assert_eq!(
        sessions,
        (57..66).map(|i| format!("codex:run-{i}")).collect()
    );
    let token = first_cursor.as_str();
    let text = a.cli(&[
        "inbox",
        "--cwd",
        CWD,
        "--limit",
        "9",
        "--max-tokens",
        "470",
        "--cursor",
        token,
    ]);
    assert!(est_tokens(text.trim_end()) <= 470);
    assert_eq!(
        text.trim_end(),
        a.mcp(json!({"cwd":CWD,"limit":9,"max_tokens":470,"cursor":token}))
            .unwrap()
            .trim_end()
    );
    for state in ["pending", "verified"] {
        assert!(!a
            .run(&["inbox", "--cwd", CWD, "--limit", "9", "--state", state, "--cursor", token])
            .status
            .success());
    }
}

#[test]
fn dormant_gate_and_invalid_requests_do_not_disclose_inbox_entries() {
    let a = Archive::build(10, |root| {
        session(
            root,
            "check",
            root.canonicalize().unwrap().to_str().unwrap(),
            START,
            CHECK,
            "CedarLaunch 真机重启尚未验证。",
        )
    });
    let cwd = a.dir.path().canonicalize().unwrap();
    let blocked = a.run(&["inbox", "--json"]);
    assert_eq!(blocked.status.code(), Some(3));
    assert!(!String::from_utf8_lossy(&blocked.stdout).contains("CedarLaunch"));
    let report: Value = serde_json::from_slice(&blocked.stdout).unwrap();
    assert_eq!(report["status"], "dormant");
    assert_eq!(report["events"], json!([]));
    assert_eq!(report["items"], json!([]));
    let denied = a.mcp(json!({"cwd":cwd})).unwrap();
    assert!(denied.contains("[dormant]") && !denied.contains("CedarLaunch"));
    let denied = a.mcp(json!({"cwd":cwd,"query":"重启"})).unwrap();
    assert!(denied.contains("[dormant]") && !denied.contains("CedarLaunch"));
    let text = a.cli(&["inbox", "--force-gate"]);
    assert!(text.contains("真机重启尚未验证"));
    assert_eq!(
        text.trim_end(),
        a.mcp(json!({"cwd":cwd,"force_gate":true}))
            .unwrap()
            .trim_end()
    );
    for args in [
        json!({}),
        json!({"cwd":" "}),
        json!({"cwd":CWD,"query":" "}),
        json!({"cwd":CWD,"limit":0}),
        json!({"cwd":CWD,"limit":65}),
        json!({"cwd":CWD,"state":"typo"}),
        json!({"cwd":CWD,"since":"invalid"}),
    ] {
        assert_eq!(a.mcp(args.clone()).unwrap_err().code, -32602, "{args}");
    }
}

#[test]
fn summaries_and_priorities_cover_the_whole_window_not_just_the_first_page() {
    let a = Archive::build(1, |root| {
        session(
            root,
            "change",
            CWD,
            START,
            "更正，CedarLaunch 自动同步改为默认关闭。",
            "已实现 CedarLaunch 本地保存。",
        );
        for n in 1..15 {
            session(
                root,
                &format!("check-{n}"),
                CWD,
                START + 10 * n,
                CHECK,
                &format!("CedarLaunch 组件{n}重启尚未验证。"),
            );
        }
    });
    let first = a.inbox(&["--max-tokens", "450"]);
    assert!(first["truncated"].as_bool().unwrap());
    assert_eq!(first["coverage"]["total_items"], 16);
    assert_eq!(
        first["coverage"]["by_status"],
        json!({"changed":1,"reported_done":1,"pending":14})
    );
    history(&first, "pending", &["组件14重启"]);
    history(&first, "changed", &["改为默认关闭"]);
    history(&first, "reported_done", &["已实现"]);
    let second = a.inbox(&["--cursor", first["next_cursor"].as_str().unwrap()]);
    assert_eq!(first["coverage"], second["coverage"]);
    let only = a.inbox(&["--state", "changed"]);
    assert_eq!(only["coverage"]["by_status"], json!({"changed":1}));
    assert_eq!(only["events"].as_array().unwrap().len(), 1);
}

#[test]
fn examples_and_subsequent_design_choices_cannot_close_a_failed_check() {
    let a = Archive::build(1, |root| {
        session(
            root,
            "failed",
            CWD,
            START,
            CHECK,
            "CedarLaunch 联调验证失败。",
        );
        session(root,"design",CWD,START+10,CHECK,
            "最终决定，CedarLaunch 联调采用双通道。\n例如，CedarLaunch 联调验证通过。\n假如 CedarLaunch 测试通过。\n下一步：");
        session(
            root,
            "parallel",
            OTHER,
            START + 20,
            CHECK,
            "CedarLaunch 联调验证通过。",
        );
    });
    let pending = a.inbox(&[]);
    assert_eq!(pending["coverage"]["total_items"], 1);
    history(&pending, "pending", &["联调验证失败", "联调采用双通道"]);
    assert_eq!(a.inbox(&["--state", "verified"])["events"], json!([]));
    let text = a.cli(&["inbox", "--cwd", "both"]);
    assert!(text.contains(CWD) && !text.contains(OTHER), "{text}");
}
