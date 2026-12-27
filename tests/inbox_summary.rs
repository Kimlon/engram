//! Compare the read-only summary against complete, unpaginated evidence.
use engram::config::Config;
use engram::mcp::{handle_rpc_checked, RpcError};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

const CWD: &str = "/work/fern";
const INBOX: &[&str] = &["inbox", "--cwd", CWD];
const RETRY: &str = "FernDesk 断线重连验证失败。";

struct Archive(TempDir, Config);

impl Archive {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let sources = dir.path().join("sessions");
        fs::create_dir(&sources).unwrap();
        let path = dir.path().join("config.json");
        let cfg = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
            "sources":[{"agent":"codex","root":sources}],
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
        fs::write(&path, cfg.to_string()).unwrap();
        Self(dir, Config::load(Some(&path)).unwrap())
    }

    fn session(&self, id: &str, cwd: &str, offset: u64, prompt: &str, response: &str) {
        let ts = 1_796_083_200 + offset;
        let meta =
            json!({"type":"session_meta","timestamp":ts,"payload":{"session_id":id,"cwd":cwd}});
        let user = json!({"type":"response_item","timestamp":ts+1,
            "payload":{"type":"message","role":"user","content":prompt}});
        let reply = json!({"type":"response_item","timestamp":ts+2,
            "payload":{"type":"message","role":"assistant","phase":"final_answer","content":response}});
        fs::write(
            self.0.path().join(format!("sessions/rollout-{id}.jsonl")),
            format!("{meta}\n{user}\n{reply}\n"),
        )
        .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(self.0.path())
            .env("HOME", self.0.path())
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

    fn inbox(&self, flags: &[&str]) -> Value {
        serde_json::from_str(&self.cli(&[INBOX, flags, &["--json"]].concat())).unwrap()
    }

    fn rpc(&self, tool: &str, args: Value) -> Result<Value, RpcError> {
        handle_rpc_checked(
            &self.1,
            self.1.kb_root.as_ref(),
            "tools/call",
            &json!({"name":tool,"arguments":args}),
        )
    }

    fn check_summary(&self, flags: &[&str]) -> Value {
        let full = self.inbox(&[flags, &["--max-tokens", "12000"]].concat());
        assert!(full.get("summary").is_none() && full.get("next_cursor").is_none());
        let all = full["items"].as_array().unwrap();
        assert!(all.iter().all(|i| i.get("evidence_stats").is_none()));
        let report = self.inbox(&[flags, &["--summary"]].concat());
        let items = report["items"].as_array().unwrap();
        let summary = &report["summary"];
        assert!(report.get("next_cursor").is_none());
        assert_eq!(report["coverage"]["total_items"], all.len());
        assert_eq!(
            report["coverage"]["by_status"],
            full["coverage"]["by_status"]
        );
        assert_eq!(summary["shown_items"], items.len());
        assert_eq!(summary["omitted_items"], all.len() - items.len());
        assert_eq!(report["events"].as_array().unwrap().len(), items.len());
        let mut ids = HashSet::new();
        let mut refs = HashSet::new();
        for item in items {
            assert!(ids.insert(item["item_id"].as_str().unwrap()));
            let original = all
                .iter()
                .find(|i| i["item_id"] == item["item_id"])
                .unwrap();
            assert_eq!(item["status"], original["status"]);
            assert_eq!(item["evidence"].as_array().unwrap().len(), 1);
            let event = &report["events"][item["evidence"][0].as_u64().unwrap() as usize];
            assert_eq!(event["cwd"], CWD);
            assert!(refs.insert(event["reference"].as_str().unwrap()));
            let evidence: Vec<_> = original["evidence"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| &full["events"][i.as_u64().unwrap() as usize])
                .collect();
            assert!(evidence.contains(&event));
            let stats = &item["evidence_stats"];
            let sessions: HashSet<_> = evidence
                .iter()
                .map(|e| e["session_id"].as_str().unwrap())
                .collect();
            let times: Vec<_> = evidence
                .iter()
                .filter_map(|e| e["origin"]["ts"].as_f64())
                .collect();
            assert_eq!(stats["total"], evidence.len());
            assert_eq!(stats["omitted"], evidence.len() - 1);
            assert_eq!(stats["sessions"], sessions.len());
            assert_eq!(stats["unknown_time"], evidence.len() - times.len());
            assert_eq!(stats.get("first_ts"), Some(&json!(times.first())));
            assert_eq!(stats.get("last_ts"), Some(&json!(times.last())));
        }
        for status in full["coverage"]["by_status"].as_object().unwrap().keys() {
            assert!(
                items.iter().any(|i| i["status"] == *status),
                "{status}: {report}"
            );
        }
        report
    }
}

fn batch() -> String {
    (0..20)
        .map(|n| format!("FernDesk 组件{n}重启尚未验证。"))
        .collect()
}

#[test]
fn summary_counts_all_matches_and_preserves_resolvable_original_quotes() {
    let a = Archive::new();
    a.session(
        "first",
        CWD,
        0,
        "更正，FernDesk 自动启动改为默认关闭。",
        "已实现 FernDesk 本地保存。FernDesk 音频播放验证通过。",
    );
    a.session("latest", CWD, 10, "核对。", &batch());
    a.session("outside", "/work/fern-other", 20, "核对。", RETRY);
    a.cli(&["build"]);
    let report = a.check_summary(&[]);
    assert_eq!(
        report["coverage"]["by_status"],
        json!({"pending":20,"reported_done":1,"changed":1})
    );
    assert!(report["summary"]["omitted_items"].as_u64().unwrap() > 0);
    assert_eq!(
        a.check_summary(&["--view", "all"])["coverage"]["by_status"]["verified"],
        1
    );
    let mut timed = a.inbox(&["--summary", "--profile"]);
    assert!(timed.as_object_mut().unwrap().remove("timings_us").unwrap()["total"].is_u64());
    assert_eq!(timed, report);
    let tiny = a.inbox(&["--summary", "--max-tokens", "1"]);
    assert!(tiny["min_tokens"].as_u64().unwrap() > 1);
    assert_eq!(tiny["items"], json!([]));
    assert_eq!(tiny["events"], json!([]));
    assert_eq!(tiny["summary"]["omitted_items"], 22);
    assert!(tiny.get("next_cursor").is_none());
    let min = tiny["min_tokens"].as_u64().unwrap().to_string();
    assert_eq!(a.inbox(&["--summary", "--max-tokens", &min]), report);

    let cli = a.cli(&[INBOX, &["--summary"]].concat());
    let rpc = a
        .rpc("engram_inbox", json!({"cwd":CWD,"summary":true}))
        .unwrap();
    assert_eq!(
        rpc["content"][0]["text"].as_str().unwrap().trim_end(),
        cli.trim_end()
    );
    assert!(
        cli.contains("待办摘要") && cli.contains("去掉 --summary"),
        "{cli}"
    );
    for event in report["events"].as_array().unwrap() {
        let at = event["reference"].as_str().unwrap();
        let session = event["session_id"].as_str().unwrap();
        assert!(cli.contains(at) && cli.contains(session));
        let opened = a.cli(&["show", session, "--at", at]);
        assert!(opened.contains("已校验") && opened.contains(event["text"].as_str().unwrap()));
    }
}

#[test]
fn summary_counts_review_and_change_once_and_rechecks_the_filtered_scope() {
    let a = Archive::new();
    a.session(
        "first",
        CWD,
        0,
        "核对。",
        &format!("{RETRY}FernDesk 自动启动尚未验证。FernDesk 音频播放尚未验证。"),
    );
    a.cli(&["build"]);
    let baseline = a.inbox(&["--limit", "1"]);
    let id = |topic: &str| {
        let row = baseline["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| {
                let index = item["evidence"][0].as_u64().unwrap() as usize;
                baseline["events"][index]["text"]
                    .as_str()
                    .unwrap()
                    .contains(topic)
            })
            .unwrap();
        row["item_id"].as_str().unwrap()
    };
    a.inbox(&["--check", id("自动启动")]);
    a.inbox(&["--ignore", id("断线重连")]);
    a.inbox(&["--limit", "1", "--checkpoint"]);
    let later = a.inbox(&["--later", id("音频播放"), "--until", "1s"]);
    let due = UNIX_EPOCH + Duration::from_secs(later["personal"]["until"].as_u64().unwrap());
    a.session(
        "retry",
        CWD,
        10,
        "改一下，FernDesk 自动启动改为默认关闭。",
        RETRY,
    );
    a.session("tip", CWD, 20, "核对。", &batch());
    a.cli(&["build"]);
    if let Ok(wait) = due.duration_since(SystemTime::now()) {
        std::thread::sleep(wait);
    }
    let read = || {
        ["inbox.json", "inbox-checkpoints.json"]
            .map(|f| fs::read(a.0.path().join("kb/_system").join(f)).unwrap())
    };
    let before = read();
    let flags = &["--limit", "1", "--catch-up"][..];
    let report = a.check_summary(flags);
    assert_eq!(report["coverage"]["extra_sessions"], 1);
    assert_eq!(report["coverage"]["total_items"], 23);
    for key in ["attention_items", "review_items"] {
        assert_eq!(report["summary"][key], 3, "{report}");
    }
    for reason in ["new_pending", "user_update", "due"] {
        assert_eq!(report["summary"][reason], 1);
        let item = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["change_reason"] == reason)
            .unwrap();
        assert_eq!(item["review_reason"], reason);
        let event = &report["events"][item["evidence"][0].as_u64().unwrap() as usize];
        assert_eq!(event["since_checkpoint"], reason != "due");
        let stats = &item["evidence_stats"];
        assert_eq!(
            stats["repeat_failures"],
            usize::from(reason == "new_pending")
        );
        assert_eq!(stats["backfilled"], 0);
        if reason == "due" {
            // Expiration is not a new piece of evidence or a new event time.
            assert_eq!(stats["total"], 1);
            assert_eq!(stats["last_ts"], event["origin"]["ts"]);
        }
    }
    let filtered =
        a.check_summary(&[flags, &["--reason", "new_pending", "--state", "pending"]].concat());
    assert_eq!(filtered["summary"]["attention_items"], 1);
    assert_eq!(filtered["summary"]["review_items"], 1);
    assert_eq!(filtered["summary"]["due"], 0);
    assert_eq!(filtered["events"][0]["session_id"], "codex:retry");
    let new = a.check_summary(&[flags, &["--reason", "new_item"]].concat());
    assert_eq!(new["coverage"]["total_items"], 20);
    assert_eq!(new["summary"]["review_items"], 0);
    let none = a.check_summary(&[flags, &["--reason", "due", "--state", "changed"]].concat());
    assert_eq!(none["summary"]["attention_items"], 0);
    assert_eq!(none["summary"]["review_items"], 0);
    assert_eq!(none["events"], json!([]));
    let review = a.check_summary(&["--view", "review"]);
    assert_eq!(review["summary"]["review_items"], 3);
    let args = [
        INBOX,
        flags,
        &["--state", "pending", "--reason", "due", "--summary"],
    ]
    .concat();
    let filters = json!({"cwd":CWD,"limit":1,"state":"pending",
        "reason":"due","summary":true,"catch_up":true});
    let rpc = a.rpc("engram_inbox", filters).unwrap();
    assert_eq!(
        rpc["content"][0]["text"].as_str().unwrap().trim_end(),
        a.cli(&args).trim_end()
    );
    assert_eq!(read(), before);
}

#[test]
fn review_quotes_the_reopening_failure_even_when_the_timestamp_is_tied() {
    let a = Archive::new();
    a.session("first", CWD, 0, "核对。", RETRY);
    a.cli(&["build"]);
    let initial = a.inbox(&[]);
    a.inbox(&["--ignore", initial["items"][0]["item_id"].as_str().unwrap()]);
    a.session("aaa", CWD, 0, "再核对。", RETRY);
    a.cli(&["build"]);
    let review = a.check_summary(&["--view", "review"]);
    assert_eq!(review["summary"]["new_pending"], 1);
    assert_eq!(review["items"][0]["status"], "uncertain");
    assert_eq!(review["events"][0]["session_id"], "codex:aaa");
    let stats = &review["items"][0]["evidence_stats"];
    assert_eq!(stats["total"], 2);
    assert_eq!(stats["first_ts"], stats["last_ts"]);
    assert_eq!(stats["repeat_failures"], 0);
}

#[test]
fn priority_examples_are_bounded_and_summary_rejects_cursors_and_writes() {
    let a = Archive::new();
    a.session("first", CWD, 10, "核对。", &batch());
    a.cli(&["build"]);
    a.inbox(&["--checkpoint"]);
    // A newly imported failure can predate a known one with the same text.
    // Its own citation must be shown when that import triggered the alert.
    a.session("repeated", CWD, 0, "核对。", &batch());
    a.cli(&["build"]);
    let report = a.check_summary(&["--since-last"]);
    assert_eq!(report["summary"]["new_pending"], 20);
    assert_eq!(report["summary"]["attention_items"], 20);
    assert_eq!(report["summary"]["shown_items"], 8);
    assert_eq!(report["summary"]["omitted_items"], 12);
    for item in report["items"].as_array().unwrap() {
        let stats = &item["evidence_stats"];
        assert_eq!(stats["backfilled"], 1);
        assert_eq!(stats["repeat_failures"], 0);
        assert_eq!(stats["first_ts"], json!(1_796_083_202.0));
        assert_eq!(stats["last_ts"], json!(1_796_083_212.0));
    }
    for event in report["events"].as_array().unwrap() {
        assert_eq!(event["session_id"], "codex:repeated");
        assert_eq!(event["since_checkpoint"], true);
    }
    // A query matching an omitted alert must not turn it into a ninth alert.
    let omitted = (0..20)
        .map(|n| format!("组件{n}重启"))
        .find(|word| !report["events"].to_string().contains(word))
        .unwrap();
    let query = format!("组件 {omitted}");
    let sample = a.check_summary(&["--since-last", "--query", &query, "--any-term"]);
    assert_eq!(sample["summary"]["added_for_terms"], 0);
    assert_eq!(sample["coverage"]["term_counts"][1]["items"], 1);
    assert_eq!(sample["coverage"]["term_counts"][1]["shown_items"], 0);
    let gap = &sample["summary"]["unshown_terms"][0];
    assert_eq!(gap["position"], 2);
    assert_eq!(gap["reason"], "attention_limit");
    assert!(sample["summary"].get("suggested_max_tokens").is_none());
    let key = gap["item_id"].as_str().unwrap();
    let detail = a.inbox(&[
        "--since-last",
        "--query",
        &query,
        "--any-term",
        "--item",
        key,
    ]);
    assert!(detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["query_match"]["term_positions"] == json!([1, 2])));
    let text = a.cli(
        &[
            INBOX,
            &["--since-last", "--query", &query, "--any-term", "--summary"],
        ]
        .concat(),
    );
    assert!(text.contains("#2 优先项已达上限"));
    assert!(text.contains(&format!("--item {key}")));
    let ids = |r: &Value| {
        r["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["item_id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&sample), ids(&report));
    assert!(sample["events"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["session_id"] == "codex:repeated"));
    let full = a.inbox(&["--max-tokens", "500"]);
    let cursor = full["next_cursor"].as_str().unwrap();
    let id = full["items"][0]["item_id"].as_str().unwrap();
    let path = a.0.path().join("kb/_system/inbox-checkpoints.json");
    let before = fs::read(&path).unwrap();
    for flags in [
        &["--cursor", cursor][..],
        &["--check", id],
        &["--ignore", id],
        &["--later", id, "--until", "7d"],
        &["--clear", id],
        &["--undo", id],
        &["--checkpoint"],
        &["--undo-checkpoint"],
    ] {
        let out = a.run(&[INBOX, &["--summary"], flags].concat());
        assert_eq!(out.status.code(), Some(2), "{flags:?} {out:?}");
    }
    let info = handle_rpc_checked(&a.1, a.1.kb_root.as_ref(), "tools/list", &json!({})).unwrap();
    for tool in info["tools"].as_array().unwrap() {
        let fields = &tool["inputSchema"]["properties"];
        if tool["name"] == "engram_inbox" {
            assert_eq!(fields["summary"]["type"], "boolean");
            assert_eq!(tool["annotations"]["readOnlyHint"], false);
        } else {
            assert!(fields.get("summary").is_none());
        }
    }
    for flags in [
        json!({"cwd":CWD,"summary":"true"}),
        json!({"cwd":CWD,"summary":1}),
        json!({"cwd":CWD,"summary":null}),
        json!({"cwd":CWD,"summary":true,"cursor":cursor}),
    ] {
        assert_eq!(a.rpc("engram_inbox", flags).unwrap_err().code, -32602);
    }
    for name in ["engram_context", "engram_decisions"] {
        assert_eq!(
            a.rpc(name, json!({"cwd":CWD,"query":"FernDesk","summary":true}))
                .unwrap_err()
                .code,
            -32602
        );
    }
    assert_eq!(
        a.rpc(
            "engram_inbox",
            json!({"cwd":CWD,"summary":false,"cursor":cursor})
        )
        .unwrap(),
        a.rpc("engram_inbox", json!({"cwd":CWD,"cursor":cursor}))
            .unwrap()
    );
    assert!(!a.0.path().join("kb/_system/inbox.json").exists());
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn new_item_summary_keeps_the_pending_evidence_when_a_decision_follows_it() {
    let a = Archive::new();
    a.session("start", CWD, 0, "核对。", "颜色可选。");
    a.cli(&["build"]);
    a.inbox(&["--checkpoint"]);
    a.session("failure", CWD, 10, "核对。", "FernDesk 联调验证失败。");
    a.session(
        "design",
        CWD,
        20,
        "核对。",
        "最终决定，FernDesk 联调采用双通道。",
    );
    a.cli(&["build"]);
    let full = a.inbox(&["--since-last"]);
    assert_eq!(full["items"][0]["change_reason"], "new_item");
    assert_eq!(full["items"][0]["evidence"], json!([0, 1]));
    let report = a.check_summary(&["--since-last"]);
    assert_eq!(report["items"][0]["status"], "pending");
    assert_eq!(report["events"][0]["kind"], "pending");
}

#[test]
fn missing_timestamps_are_counted_without_fabricating_a_time_or_failure_order() {
    let a = Archive::new();
    a.session(
        "known",
        CWD,
        0,
        "改一下，FernDesk 断线重连改为默认关闭。",
        RETRY,
    );
    a.session("unknown", CWD, 10, "核对。", RETRY);
    a.cli(&["build"]);
    let db = rusqlite::Connection::open(a.0.path().join("kb/_system/engram.db")).unwrap();
    db.execute(
        "UPDATE source_records SET timeline_json='[]' WHERE canonical_id='codex:unknown'",
        [],
    )
    .unwrap();
    drop(db);
    let latest = a.check_summary(&["--limit", "1"]);
    let stats = &latest["items"][0]["evidence_stats"];
    assert_eq!(stats["unknown_time"], 1);
    assert!(stats["first_ts"].is_null() && stats["last_ts"].is_null());

    let mixed = a.check_summary(&[]);
    let stats = &mixed["items"][0]["evidence_stats"];
    assert_eq!(stats["total"], 3);
    assert_eq!(stats["sessions"], 2);
    assert_eq!(stats["unknown_time"], 1);
    assert_eq!(stats["first_ts"], json!(1_796_083_201.0));
    assert_eq!(stats["last_ts"], json!(1_796_083_202.0));
    assert_eq!(stats["repeat_failures"], 0);
}

#[test]
fn compact_pages_retain_order_and_disambiguate_previews_across_cursors() {
    let a = Archive::new();
    let prefix = "轻量离线预览".repeat(11);
    a.session(
        "alpha",
        CWD,
        1,
        "核对。",
        &format!("{prefix}手机验证失败。"),
    );
    a.session("beta", CWD, 2, "核对。", &format!("{prefix}平板验证失败。"));
    a.session("seed", CWD, 0, "核对。", &batch());
    a.cli(&["build"]);
    let full = a.inbox(&["--max-tokens", "12000"]);
    let expected = full["items"].as_array().unwrap();
    assert_eq!(expected.len(), 22);
    let mut cursor = None::<String>;
    let mut offset = 0;
    let mut pages = 0;
    loop {
        let mut flags = vec!["--compact"];
        if let Some(c) = &cursor {
            flags.extend(["--cursor", c]);
        }
        let low = a.inbox(&[&flags[..], &["--max-tokens", "1"]].concat());
        assert_eq!(low["items"], json!([]));
        assert_eq!(low["events"], json!([]));
        assert!(low.get("next_cursor").is_none());
        let min = low["min_tokens"].as_u64().unwrap();
        let budget = if pages < 2 { min } else { 650 }.to_string();
        flags.extend(["--max-tokens", &budget]);
        let page = a.inbox(&flags);
        let text = a.cli(&[INBOX, &flags[..]].concat());
        let rows = page["items"].as_array().unwrap();
        assert!(!rows.is_empty());
        assert_eq!(page["coverage"]["total_items"], expected.len());
        assert_eq!(page["events"].as_array().unwrap().len(), rows.len());
        for row in rows {
            let orig = &expected[offset];
            assert_eq!(row["item_id"], orig["item_id"]);
            assert_eq!(row["status"], orig["status"]);
            assert!(text.contains(row["item_id"].as_str().unwrap()));
            let event = &page["events"][row["evidence"][0].as_u64().unwrap() as usize];
            assert_eq!(
                event,
                &full["events"][orig["evidence"][0].as_u64().unwrap() as usize]
            );
            if offset < 2 {
                assert_eq!(rows.len(), 1);
                assert!(text.contains(event["session_id"].as_str().unwrap()));
                assert!(text.contains(event["location"].as_str().unwrap()));
            }
            offset += 1;
        }
        pages += 1;
        let Some(next) = page["next_cursor"].as_str() else {
            break;
        };
        assert!(text.contains(next));
        if pages == 1 {
            assert!(!a
                .run(&[INBOX, &["--cursor", next]].concat())
                .status
                .success());
            let regular = a.inbox(&["--max-tokens", "450"]);
            let token = regular["next_cursor"].as_str().unwrap();
            assert!(!a
                .run(&[INBOX, &["--compact", "--cursor", token]].concat())
                .status
                .success());
        }
        cursor = Some(next.to_owned());
    }
    assert_eq!(offset, expected.len());
    assert!(pages > 2);
}

#[test]
fn query_reaches_an_unshown_part_of_a_statement_without_replacing_its_reference() {
    let a = Archive::new();
    let filler = "在离线重连的过程中保留草稿".repeat(20);
    // The normal citation centers on the failure near the end of this statement.
    let msg = format!("FernDesk 归档说明。独立窗口 Luna[2]+ {filler}验证失败。");
    a.session("long", CWD, 0, "核对。", &msg);
    a.cli(&["build"]);
    let original = a.inbox(&["--view", "all"]);
    let old = &original["events"][0];
    assert!(old["clipped"].as_bool().unwrap());
    assert!(!old["text"].as_str().unwrap().contains("Luna"));
    for mode in [&["--summary"][..], &["--compact"], &[]] {
        let flags = [&["--query", "luna[2]+"][..], mode].concat();
        let result = a.inbox(&flags);
        assert_eq!(
            result["items"][0]["item_id"],
            original["items"][0]["item_id"]
        );
        let hit = &result["events"][0]["query_match"];
        assert_eq!(result["events"][0]["reference"], old["reference"]);
        assert_eq!(result["events"][0]["text"], old["text"]);
        assert_ne!(hit["reference"], old["reference"]);
        let snippet = hit["text"].as_str().unwrap();
        assert!(snippet.contains("Luna[2]+"));
        let rendered = a.cli(&[INBOX, &flags].concat());
        assert!(rendered.contains(snippet));
        let opened = a.cli(&[
            "show",
            "codex:long",
            "--at",
            hit["reference"].as_str().unwrap(),
        ]);
        assert!(opened.contains("已校验") && opened.contains(snippet));
    }
    for q in ["归档说明", "codex:long", CWD, "状态不确定"] {
        assert_eq!(a.inbox(&["--query", q])["items"], json!([]));
    }
}

#[test]
fn keyword_jumps_and_consecutive_pages_are_bound_to_the_same_query() {
    let a = Archive::new();
    for i in 0..14 {
        a.session(&format!("retry-{i}"), CWD, i * 2, "核对。", RETRY);
    }
    a.session("pass", CWD, 40, "核对。", "FernDesk 断线重连验证通过。");
    a.cli(&["build"]);
    let summary = a.inbox(&["--query", "验证通过", "--summary"]);
    let id = summary["items"][0]["item_id"].as_str().unwrap();
    let flags = &["--query", "验证通过", "--item", id][..];
    let too_small = a.inbox(&[flags, &["--max-tokens", "1"]].concat());
    assert_eq!(too_small["items"], json!([]));
    assert!(too_small["detail"].get("next_match_cursor").is_none());
    let min = too_small["min_tokens"].as_u64().unwrap().to_string();
    let first_flags = [flags, &["--max-tokens", &min]].concat();
    let first = a.inbox(&first_flags);
    let next = first["next_cursor"].as_str().unwrap();
    let jump = first["detail"]["next_match_cursor"].as_str().unwrap();
    assert_ne!(next, jump);
    let text = a.cli(&[INBOX, &first_flags].concat());
    assert!(text.contains(next) && text.contains(jump));
    let rpc=a.rpc("engram_inbox",json!({"cwd":CWD,"item":id,"query":"验证通过","max_tokens":min.parse::<u64>().unwrap()})).unwrap();
    assert_eq!(
        rpc["content"][0]["text"].as_str().unwrap().trim_end(),
        text.trim_end()
    );
    assert_eq!(first["items"][0]["status"], "verified");
    assert_eq!(first["items"][0]["matching_evidence"], 1);
    assert_eq!(first["detail"]["shown"], 1);
    assert!(first["events"][0].get("query_match").is_none());
    let sequential = a.inbox(&[flags, &["--cursor", next]].concat());
    assert_eq!(sequential["detail"]["offset"], 1);
    let last = a.inbox(&[flags, &["--cursor", jump]].concat());
    assert_eq!(last["detail"], json!({"offset":14,"shown":1,"remaining":0}));
    assert_eq!(last["events"], summary["events"]);
    for c in [next, jump] {
        // Both literals match exactly the same statement and snippet.
        let rejected = a.run(&[INBOX, &["--item", id, "--query", "通过", "--cursor", c]].concat());
        assert!(!rejected.status.success());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("stale cursor"));
    }
}

#[test]
fn query_filter_preserves_catch_up_reasons_and_does_not_overwrite_checkpoints() {
    let a = Archive::new();
    a.session("base", CWD, 0, "核对。", "FernDesk 断线重连尚未验证。");
    a.cli(&["build"]);
    let base = a.inbox(&[]);
    a.inbox(&["--ignore", base["items"][0]["item_id"].as_str().unwrap()]);
    a.inbox(&["--limit", "1", "--checkpoint"]);
    a.session("failure", CWD, 10, "核对。", RETRY);
    a.session("tip", CWD, 20, "核对。", &batch());
    a.cli(&["build"]);
    let read = || {
        ["inbox.json", "inbox-checkpoints.json"]
            .map(|f| fs::read(a.0.path().join("kb/_system").join(f)).unwrap())
    };
    let before = read();
    let filters = &[
        "--catch-up",
        "--limit",
        "1",
        "--reason",
        "new_pending",
        "--query",
        "尚未验证",
    ][..];
    let full = a.inbox(filters);
    assert_eq!(full["coverage"]["total_items"], 1);
    assert_eq!(full["coverage"]["matching_evidence"], 1);
    assert_eq!(full["items"][0]["change_reason"], "new_pending");
    assert_eq!(full["items"][0]["review_reason"], "new_pending");
    assert_eq!(full["items"][0]["evidence"], json!([0, 1]));
    assert_eq!(full["events"][0]["since_checkpoint"], false);
    assert_eq!(full["events"][1]["since_checkpoint"], true);
    for mode in ["--summary", "--compact"] {
        let r = a.inbox(&[filters, &[mode]].concat());
        assert_eq!(r["events"], json!([full["events"][0]]));
        assert_eq!(r["items"][0]["item_id"], full["items"][0]["item_id"]);
        assert_eq!(r["items"][0]["evidence_stats"]["total"], 2);
        assert_eq!(r["items"][0]["needs_review"], true);
    }
    let search = &[
        "--catch-up",
        "--limit",
        "1",
        "--compact",
        "--query",
        "组件",
        "--max-tokens",
        "500",
    ][..];
    let page = a.inbox(search);
    let token = page["next_cursor"].as_str().unwrap();
    assert_eq!(page["coverage"]["total_items"], 20);
    let retry = a.inbox(&[search, &["--cursor", token]].concat());
    assert_ne!(page["items"][0]["item_id"], retry["items"][0]["item_id"]);
    let other = a.run(
        &[
            INBOX,
            &[
                "--catch-up",
                "--limit",
                "1",
                "--compact",
                "--query",
                "组件",
                "--view",
                "active",
                "--cursor",
                token,
            ],
        ]
        .concat(),
    );
    assert!(!other.status.success());
    let changed = a.run(
        &[
            INBOX,
            &[
                "--catch-up",
                "--limit",
                "1",
                "--compact",
                "--query",
                "重启",
                "--cursor",
                token,
            ],
        ]
        .concat(),
    );
    assert!(!changed.status.success());
    assert_eq!(read(), before);
}

#[test]
fn empty_summary_distinguishes_unchanged_items_from_state_and_reason_exclusions() {
    let a = Archive::new();
    a.session("check", CWD, 0, "核对。", RETRY);
    a.session("done", CWD, 10, "核对。", "FernDesk 自动启动验证通过。");
    a.cli(&["build"]);
    a.inbox(&["--checkpoint"]);
    let flags = &["--since-last", "--query", "FernDesk", "--summary"][..];
    let unchanged = a.inbox(flags);
    assert_eq!(unchanged["coverage"]["empty"]["excluded_by_view"], 2);
    let args = [flags, &["--reason", "due", "--state", "pending"]].concat();
    let r = a.inbox(&args);
    assert_eq!(
        r["coverage"]["empty"],
        json!({
            "reason":"filtered", "matched_items":2, "excluded_by_state":1,
            "excluded_by_reason":1, "excluded_by_view":0, "partial":false,
        })
    );
    let text = a.cli(&[INBOX, &args].concat());
    assert!(text.contains("--reason") && text.contains("--state"));
    assert!(!text.contains("--item") && !text.contains("FernDesk"));
}

#[test]
fn partial_extraction_does_not_claim_an_exhaustive_query_miss() {
    let a = Archive::new();
    let many = (0..74)
        .map(|n| format!("FernDesk 组件{n}重启尚未验证。"))
        .collect::<String>();
    a.session("crowded", CWD, 0, "核对。", &many);
    a.cli(&["build"]);
    let flags = &["--query", "组件73", "--compact"][..];
    let r = a.inbox(flags);
    assert_eq!(r["coverage"]["limited_sessions"], 1);
    assert_eq!(r["coverage"]["empty"]["reason"], "partial_scan");
    assert_eq!(r["coverage"]["empty"]["partial"], true);
    let text = a.cli(&[INBOX, flags].concat());
    assert!(text.contains("engram search") && !text.contains("组件73"));
    let tiny = a.inbox(&[flags, &["--max-tokens", "1"]].concat());
    assert_eq!(tiny["coverage"]["empty"], r["coverage"]["empty"]);
    let min = tiny["min_tokens"].as_u64().unwrap().to_string();
    assert_eq!(a.inbox(&[flags, &["--max-tokens", &min]].concat()), r);
}

#[test]
fn distant_terms_keep_separate_verifiable_source_positions_and_compact_preview() {
    let a = Archive::new();
    let gap = "在🪴离线重连的过程中保留草稿".repeat(20);
    let msg = format!("FernDesk 归档说明。独立窗口 Luna[2]+ {gap}分屏测试{gap}真机验证失败。");
    a.session("apart", CWD, 0, "核对。", &msg);
    a.cli(&["build"]);
    let old = a.inbox(&["--view", "all"]);
    let id = old["items"][0]["item_id"].as_str().unwrap();
    let query = "验证失败 Luna[2]+ 分屏 分屏测试 真机";
    let flags = &["--query", query, "--all-terms"][..];
    let result = a.inbox(flags);
    assert_eq!(result["coverage"]["matching_evidence"], 1);
    assert_eq!(result["items"][0]["item_id"], id);
    let e = &result["events"][0];
    assert_eq!(e["reference"], old["events"][0]["reference"]);
    assert_eq!(e["text"], old["events"][0]["text"]);
    let hit = &e["query_match"];
    assert_eq!(hit["additional"].as_array().unwrap().len(), 2);
    let text = a.cli(&[INBOX, flags].concat());
    let rpc = a
        .rpc(
            "engram_inbox",
            json!({"cwd":CWD,"query":query,"all_terms":true}),
        )
        .unwrap();
    assert_eq!(
        text.trim_end(),
        rpc["content"][0]["text"].as_str().unwrap().trim_end()
    );
    for (piece, word) in [
        (hit, "Luna[2]+"),
        (&hit["additional"][0], "分屏测试"),
        (&hit["additional"][1], "真机验证失败"),
    ] {
        let quote = piece["text"].as_str().unwrap();
        let reference = piece["reference"].as_str().unwrap();
        assert!(quote.contains(word) && msg.contains(quote));
        assert!(text.contains(quote) && text.contains(reference));
        let source = a.cli(&["show", "codex:apart", "--at", reference]);
        assert!(source.contains("已校验") && source.contains(quote));
    }
    for mode in [&["--summary"][..], &["--compact"], &["--item", id]] {
        let r = a.inbox(&[flags, mode].concat());
        assert_eq!(r["events"][0], *e);
        if mode == ["--compact"] {
            let preview = r["items"][0]["preview"].as_str().unwrap();
            assert!(preview.chars().count() <= 66);
            for w in ["Luna[2]+", "…", "分屏测试", "真机验证失败"] {
                assert!(preview.contains(w), "{preview}");
            }
        }
    }
    // At the 128-character boundary the full quote must never be truncated
    // to the compact preview size. Overlapping terms need only one reference.
    let phrase: String = gap.chars().take(128).collect();
    let exact = a.inbox(&["--query", &phrase, "--all-terms"]);
    assert_eq!(exact["events"][0]["query_match"]["text"], phrase);
    let repeated = "真机 ".repeat(42);
    let once = a.inbox(&["--query", &repeated, "--all-terms"]);
    assert_eq!(once["coverage"]["matching_evidence"], 1);
    assert!(once["events"][0]["query_match"].get("additional").is_none());
    // Adding a word from another statement must not highlight that statement.
    let any = a.inbox(&[
        "--query",
        "归档说明 验证失败 Luna[2]+ 分屏 分屏测试 真机",
        "--any-term",
    ]);
    let mut marked = any["events"][0]["query_match"].clone();
    assert_eq!(
        marked
            .as_object_mut()
            .unwrap()
            .remove("term_positions")
            .unwrap(),
        json!([2, 3, 4, 5, 6])
    );
    assert_eq!(&marked, hit);
    let miss = a.inbox(&["--query", "归档说明 真机", "--all-terms"]);
    assert_eq!(miss["coverage"]["empty"]["reason"], "no_match");
}

#[test]
fn all_terms_cursors_bind_mode_and_query_even_if_the_same_statements_match() {
    let a = Archive::new();
    a.session("base", CWD, 0, "核对。", RETRY);
    a.cli(&["build"]);
    a.inbox(&["--limit", "1", "--checkpoint"]);
    a.session("batch", CWD, 10, "核对。", &batch());
    a.session("tip", CWD, 20, "核对。", "FernDesk 自动启动验证通过。");
    a.cli(&["build"]);
    let path = a.0.path().join("kb/_system/inbox-checkpoints.json");
    let checkpoint = fs::read(&path).unwrap();
    let base = &[
        "--catch-up",
        "--limit",
        "1",
        "--compact",
        "--max-tokens",
        "500",
    ][..];
    let opts = &["--query", "组件", "--all-terms"][..];
    let first = a.inbox(&[base, opts].concat());
    assert_eq!(first["coverage"]["total_items"], 20);
    let token = first["next_cursor"].as_str().unwrap();
    let cursor = &["--cursor", token][..];
    let next = a.inbox(&[base, opts, cursor].concat());
    assert_ne!(first["items"][0]["item_id"], next["items"][0]["item_id"]);
    for changed in [
        &["--query", "组件"][..],
        &["--query", "重启", "--all-terms"],
        &["--query", "组件 重启", "--all-terms"],
        &["--query", "组件", "--any-term"],
    ] {
        let r = a.run(&[INBOX, base, changed, cursor].concat());
        assert!(!r.status.success() && String::from_utf8_lossy(&r.stderr).contains("stale cursor"));
    }
    let filtered = a.inbox(
        &[
            base,
            &["--query", "未验证 组件", "--all-terms", "--reason", "due"],
        ]
        .concat(),
    );
    assert_eq!(filtered["coverage"]["empty"]["excluded_by_reason"], 20);
    let any = &["--query", "组件 重启", "--any-term", "--reason", "new_item"][..];
    let mut ids = HashSet::new();
    let mut page = a.inbox(&[base, any].concat());
    loop {
        assert_eq!(page["coverage"]["total_items"], 20);
        assert_eq!(page["coverage"]["matching_evidence"], 20);
        let shown = page["items"].as_array().unwrap().len();
        assert!(shown > 0);
        assert_eq!(
            page["coverage"]["term_counts"],
            json!([
                {"position":1,"items":20,"evidence":20,"shown_items":shown,"shown_evidence":shown},
                {"position":2,"items":20,"evidence":20,"shown_items":shown,"shown_evidence":shown}
            ])
        );
        for item in page["items"].as_array().unwrap() {
            assert!(ids.insert(item["item_id"].as_str().unwrap().to_owned()));
            assert_eq!(item["change_reason"], "new_item");
            assert_eq!(item["matching_evidence"], 1);
        }
        let Some(c) = page.get("next_cursor") else {
            break;
        };
        page = a.inbox(&[base, any, &["--cursor", c.as_str().unwrap()]].concat());
    }
    assert_eq!(ids.len(), 20);
    assert_eq!(fs::read(path).unwrap(), checkpoint);
}

#[test]
fn missing_terms_consider_only_the_requested_changes_not_the_whole_checkpoint() {
    let a = Archive::new();
    a.session("prior", CWD, 0, "核对。", RETRY);
    a.cli(&["build"]);
    a.inbox(&["--checkpoint"]);
    let path = a.0.path().join("kb/_system/inbox-checkpoints.json");
    let before = fs::read(&path).unwrap();
    a.session("new", CWD, 10, "核对。", "FernDesk 离线打印尚未验证。");
    a.cli(&["build"]);
    let flags = &["--query", "断线重连 离线打印", "--all-terms", "--summary"][..];
    let all = a.inbox(flags);
    assert_eq!(all["coverage"]["empty"]["terms"]["reason"], "split_items");
    let changes = a.inbox(&[flags, &["--since-last"]].concat());
    assert_eq!(
        changes["coverage"]["empty"]["terms"],
        json!({"reason":"some_missing","total":2,"matched":1,"missing_positions":[1]})
    );
    let due = a.inbox(&[flags, &["--reason", "due"]].concat());
    assert_eq!(due["coverage"]["empty"]["terms"]["reason"], "none_found");
    assert_eq!(due["coverage"]["empty"]["excluded_by_reason"], 0);
    assert_eq!(due["coverage"]["matching_evidence"], 0);
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn diagnosis_uses_the_unclipped_source_and_handles_the_maximum_number_of_terms() {
    let a = Archive::new();
    let words: Vec<_> = (0..64)
        .map(|n| char::from_u32(0x3400 + n).unwrap().to_string())
        .collect();
    let msg = format!(
        "独立窗口 {} {}验证失败。",
        words[63],
        "调试期间保留草稿".repeat(48)
    );
    a.session("clip", CWD, 0, "核对。", &msg);
    a.cli(&["build"]);
    let original = a.inbox(&["--view", "all"]);
    let event = &original["events"][0];
    assert_eq!(event["clipped"], true);
    assert!(!event["text"].as_str().unwrap().contains(&words[63]));
    let query = words.join(" ");
    let flags = &["--query", &query, "--all-terms", "--compact"][..];
    let full = a.inbox(flags);
    assert_eq!(
        full["coverage"]["empty"]["terms"],
        json!({"reason":"some_missing","total":64,"matched":1,"missing_positions":(1..64).collect::<Vec<_>>()})
    );
    let tiny = a.inbox(&[flags, &["--max-tokens", "1"]].concat());
    let min = tiny["min_tokens"].as_u64().unwrap().to_string();
    assert_eq!(a.inbox(&[flags, &["--max-tokens", &min]].concat()), full);
    let unicode = a.inbox(&["--query", "K k K 验证", "--all-terms"]);
    assert_eq!(
        unicode["coverage"]["empty"]["terms"],
        json!({"reason":"some_missing","total":2,"matched":1,"missing_positions":[1]})
    );
}

#[test]
fn any_term_jump_reopens_the_hit_and_rejects_mode_changes_in_both_directions() {
    let a = Archive::new();
    for n in 0..12 {
        a.session(&format!("fail-{n}"), CWD, n * 10, "核对。", RETRY);
    }
    a.session("pass", CWD, 150, "核对。", "FernDesk 断线重连验证通过。");
    a.cli(&["build"]);
    let words = "通过 另一个词";
    let summary = a.inbox(&["--query", words, "--any-term", "--summary"]);
    let id = summary["items"][0]["item_id"].as_str().unwrap();
    assert_eq!(
        summary["events"][0]["query_match"]["term_positions"],
        json!([1])
    );
    let base = &["--item", id, "--query", "通过"][..];
    for mode in [&["--any-term"][..], &["--all-terms"], &[]] {
        let flags = [base, mode].concat();
        let tiny = a.inbox(&[&flags[..], &["--max-tokens", "1"]].concat());
        assert!(tiny["coverage"].get("empty").is_none());
        let budget = tiny["min_tokens"].as_u64().unwrap().to_string();
        let first = a.inbox(&[&flags[..], &["--max-tokens", &budget]].concat());
        let next = first["next_cursor"].as_str().unwrap();
        let jump = first["detail"]["next_match_cursor"].as_str().unwrap();
        assert_ne!(jump, next);
        let last = a.inbox(&[&flags[..], &["--cursor", jump]].concat());
        assert_eq!(last["detail"]["offset"], 12);
        if mode == ["--any-term"] {
            assert_eq!(last["events"], summary["events"]);
            for r in [&tiny, &first] {
                assert_eq!(
                    r["coverage"]["term_counts"],
                    json!([
                        {"position":1,"items":1,"evidence":1,"shown_items":0,"shown_evidence":0}
                    ])
                );
            }
            assert_eq!(
                last["coverage"]["term_counts"],
                json!([
                    {"position":1,"items":1,"evidence":1,"shown_items":1,"shown_evidence":1}
                ])
            );
        }
        for other in [&["--any-term"][..], &["--all-terms"], &[]] {
            if other == mode {
                continue;
            }
            for cursor in [next, jump] {
                let r = a.run(&[INBOX, base, other, &["--cursor", cursor]].concat());
                assert!(
                    !r.status.success()
                        && String::from_utf8_lossy(&r.stderr).contains("stale cursor")
                );
            }
        }
    }
    // An earlier opt-in must not become the new default for this project.
    assert_eq!(a.inbox(&["--query", words])["items"], json!([]));
}

#[test]
fn term_counts_cover_the_last_input_position_and_fit_the_retry_budget() {
    let a = Archive::new();
    let words: Vec<_> = (0..64)
        .map(|n| char::from_u32(0x3400 + n).unwrap().to_string())
        .collect();
    let msg = format!(
        "独立窗口 {} {} {} 验证失败。",
        words[0], words[63], words[63]
    );
    a.session("last", CWD, 0, "核对。", &msg);
    a.cli(&["build"]);
    let q = words.join(" ");
    for mode in [&[][..], &["--summary"], &["--compact"]] {
        let flags = [&["--query", &q, "--any-term"][..], mode].concat();
        let tiny = a.inbox(&[&flags, &["--max-tokens", "1"][..]].concat());
        let budget = tiny["min_tokens"].as_u64().unwrap().to_string();
        let args = [&flags, &["--max-tokens", &budget][..]].concat();
        let fit = a.inbox(&args);
        assert!(!fit["truncated"].as_bool().unwrap());
        assert_eq!(fit["coverage"]["term_counts"].as_array().unwrap().len(), 64);
        if mode == ["--summary"] {
            let gaps = tiny["summary"]["unshown_terms"].as_array().unwrap();
            assert_eq!(gaps.len(), 2);
            assert_eq!(gaps[0]["position"], 1);
            assert_eq!(gaps[1]["position"], 64);
            assert!(gaps.iter().all(|t| t["reason"] == "budget"));
            assert!(gaps
                .iter()
                .all(|t| t["item_id"] == fit["items"][0]["item_id"]));
            assert!(tiny["summary"].get("suggested_max_tokens").is_none());
            assert!(fit["summary"].get("unshown_terms").is_none());
        }
        for i in 0..64 {
            let n = usize::from(i == 0 || i == 63);
            assert_eq!(
                tiny["coverage"]["term_counts"][i],
                json!({"position":i+1,"items":n,"evidence":n,"shown_items":0,"shown_evidence":0})
            );
            assert_eq!(
                fit["coverage"]["term_counts"][i],
                json!({"position":i+1,"items":n,"evidence":n,"shown_items":n,"shown_evidence":n})
            );
        }
        let text = a.cli(&[INBOX, &args].concat());
        assert!(text.contains("#64 1/1项 1/1条") && text.contains("验证失败"));
        assert!(text.contains(fit["items"][0]["item_id"].as_str().unwrap()));
    }
}

#[test]
fn optional_examples_favor_rare_terms_without_raising_the_retry_budget() {
    let a = Archive::new();
    a.session("rare", CWD, 0, "核对。", "QuartzNote 蓝牙配对验证失败。");
    a.session("first", CWD, 10, "核对。", "VioletDesk 自动启动验证失败。");
    a.session("second", CWD, 20, "核对。", "VioletDesk 离线同步验证失败。");
    a.session("main", CWD, 30, "核对。", RETRY);
    a.cli(&["build"]);
    let flags = &["--query", "VioletDesk 蓝牙 FernDesk", "--any-term"][..];
    let report = a.check_summary(flags);
    assert_eq!(report["summary"]["added_for_terms"], 2);
    let examples = report["items"].as_array().unwrap();
    let sessions = examples
        .iter()
        .map(|item| &report["events"][item["evidence"][0].as_u64().unwrap() as usize]["session_id"])
        .collect::<Vec<_>>();
    assert_eq!(sessions, ["codex:main", "codex:rare", "codex:second"]);
    let with_budget =
        |budget: &str| a.inbox(&[flags, &["--summary", "--max-tokens", budget]].concat());
    let tiny = with_budget("1");
    let fit = with_budget(&tiny["min_tokens"].to_string());
    let suggested = fit["summary"]["suggested_max_tokens"].as_u64().unwrap();
    assert!(suggested > tiny["min_tokens"].as_u64().unwrap());
    assert_eq!(tiny["summary"]["suggested_max_tokens"], suggested);
    assert_eq!(with_budget(&suggested.to_string()), report);
    assert!(report["summary"].get("suggested_max_tokens").is_none());
    assert_eq!(fit["summary"]["added_for_terms"], 0);
    assert_eq!(fit["summary"]["shown_items"], 1);
    assert_eq!(fit["summary"]["omitted_items"], 3);
    assert_eq!(fit["truncated"], false);
    assert!(fit.get("min_tokens").is_none());
    assert_eq!(fit["items"][0]["item_id"], examples[0]["item_id"]);
    assert_eq!(fit["events"][0]["session_id"], "codex:main");
    assert_eq!(fit["coverage"]["term_counts"][1]["shown_evidence"], 0);
    let missing = fit["summary"]["unshown_terms"].as_array().unwrap();
    assert_eq!(missing.len(), 2);
    assert_eq!(missing[0]["position"], 1);
    assert_eq!(missing[1]["position"], 2);
    assert!(missing.iter().all(|t| t["reason"] == "budget"));
    assert!(report["summary"].get("unshown_terms").is_none());
    let text = a.cli(
        &[
            INBOX,
            flags,
            &["--summary", "--max-tokens", &tiny["min_tokens"].to_string()],
        ]
        .concat(),
    );
    assert!(text.contains("预算不足") && text.contains("断线重连验证失败"));
    assert!(!text.contains("truncated"));
}

#[test]
fn a_budget_hint_can_change_the_quote_but_must_not_lose_a_visible_term() {
    let a = Archive::new();
    a.session("old", CWD, 0, "核对。", "QuartzNote 蓝牙配对验证失败。");
    a.session(
        &"longer".repeat(26),
        CWD,
        10,
        "核对。",
        "QuartzNote 蓝牙配对验证通过。",
    );
    a.session("main", CWD, 20, "核对。", "FernDesk 自动启动验证通过。");
    a.cli(&["build"]);
    // Both quotes of the second item contain 蓝牙. Only the longer one also
    // contains the full verification phrase. The shorter one mentions 失败.
    for extra in ["", " 失败"] {
        let query = format!("FernDesk 蓝牙 配对验证通过{extra}");
        let summary = |n: u64| {
            a.inbox(&[
                "--query",
                &query,
                "--any-term",
                "--summary",
                "--max-tokens",
                &n.to_string(),
            ])
        };
        let tiny = summary(1);
        let high = tiny["summary"]["suggested_max_tokens"].as_u64().unwrap();
        let short = summary(high - 1);
        let long = summary(high);
        assert_eq!(short["summary"]["shown_items"], 2);
        assert_eq!(short["coverage"]["term_counts"][2]["shown_items"], 0);
        assert_eq!(long["coverage"]["term_counts"][2]["shown_items"], 1);
        if extra.is_empty() {
            assert_eq!(short["summary"]["suggested_max_tokens"], high);
            assert_eq!(short["summary"]["unshown_terms"][0]["reason"], "budget");
        } else {
            assert_eq!(short["coverage"]["term_counts"][3]["shown_items"], 1);
            assert_eq!(long["coverage"]["term_counts"][3]["shown_items"], 0);
            assert!(short["summary"].get("suggested_max_tokens").is_none());
            assert_eq!(
                short["summary"]["unshown_terms"][0]["reason"],
                "other_evidence"
            );
        }
    }
}

#[test]
fn large_summary_hints_respect_the_cli_ceiling_and_identify_the_mcp_limit() {
    let a = Archive::new();
    let words: Vec<_> = (0..64)
        .map(|n| char::from_u32(0x3400 + n).unwrap().to_string())
        .collect();
    for (i, group) in words.chunks(16).enumerate() {
        let msg = group
            .iter()
            .enumerate()
            .map(|(j, w)| {
                format!("QuartzNote 独立组件{i}编号{j} {w} 恢复网络连接之后的自动启动尚未验证。")
            })
            .collect::<String>();
        a.session(&format!("session-{i}"), CWD, i as u64 * 10, "核对。", &msg);
    }
    a.cli(&["build"]);
    let query = words.join(" ");
    let flags = &["--query", &query, "--any-term", "--summary"][..];
    let initial = a.inbox(flags);
    assert_eq!(initial["coverage"]["total_items"], 64);
    let high = initial["summary"]["suggested_max_tokens"].as_u64().unwrap();
    assert!((6001..=12000).contains(&high), "{high}");
    let mcp = a
        .rpc(
            "engram_inbox",
            json!({"cwd":CWD,"query":query,"summary":true,"any_term":true,"max_tokens":6000}),
        )
        .unwrap();
    assert!(mcp["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains(&format!("仅 CLI 可试 --max-tokens {high}")));
    let retry = a.inbox(&[flags, &["--max-tokens", &high.to_string()]].concat());
    assert_eq!(retry["summary"]["shown_items"], 64);
    assert!(retry["summary"].get("suggested_max_tokens").is_none());
    assert!(retry["summary"].get("unshown_terms").is_none());
    assert!(!retry["truncated"].as_bool().unwrap());
    let text = a.cli(&[INBOX, flags, &["--max-tokens", &high.to_string()]].concat());
    assert!(!text.contains("truncated"));
    assert_eq!(text.matches("--item i1-").count(), 64);
}

#[test]
fn an_eligible_example_takes_precedence_over_another_quote_from_the_same_item() {
    let a = Archive::new();
    a.session("old", CWD, 0, "核对。", RETRY);
    a.session(
        "another",
        CWD,
        10,
        "核对。",
        "QuartzNote 蓝牙配对验证失败。",
    );
    a.session("done", CWD, 20, "核对。", "QuartzNote 蓝牙配对验证通过。");
    a.session("fixed", CWD, 30, "核对。", "FernDesk 断线重连验证通过。");
    a.cli(&["build"]);
    let flags = &["--query", "失败 通过", "--any-term", "--summary"][..];
    let tiny = a.inbox(&[flags, &["--max-tokens", "1"]].concat());
    let fit = a.inbox(&[flags, &["--max-tokens", &tiny["min_tokens"].to_string()]].concat());
    assert_eq!(fit["summary"]["shown_items"], 1);
    assert_eq!(fit["summary"]["unshown_terms"][0]["position"], 1);
    assert_eq!(fit["summary"]["unshown_terms"][0]["reason"], "budget");
    assert!(a.inbox(flags)["summary"].get("unshown_terms").is_none());
}

#[test]
fn extra_quote_can_be_older_than_the_status_it_helps_locate() {
    let a = Archive::new();
    a.session("failed", CWD, 0, "核对。", RETRY);
    a.session("fixed", CWD, 10, "核对。", "FernDesk 断线重连验证通过。");
    a.session("main", CWD, 20, "核对。", "FernDesk 自动启动验证通过。");
    a.cli(&["build"]);
    let report = a.check_summary(&["--query", "验证 失败", "--any-term"]);
    assert_eq!(report["summary"]["added_for_terms"], 1);
    let extra = &report["items"][1];
    assert_eq!(extra["status"], "verified");
    assert_eq!(extra["evidence_stats"]["total"], 2);
    let event = &report["events"][extra["evidence"][0].as_u64().unwrap() as usize];
    assert_eq!(event["session_id"], "codex:failed");
    assert_eq!(event["query_match"]["term_positions"], json!([1, 2]));
}
