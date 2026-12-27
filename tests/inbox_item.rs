//! Open one inbox revision from the CLI or MCP without changing marks or checkpoints.
use engram::config::Config;
use engram::mcp::{handle_rpc_checked, RpcError};
use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const CWD: &str = "/work/fern";
const OTHER: &str = "/archive/fern";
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

    fn session(&self, id: &str, cwd: &str, offset: u64, response: &str) {
        let ts = 1_796_083_200 + offset;
        let meta =
            json!({"type":"session_meta","timestamp":ts,"payload":{"session_id":id,"cwd":cwd}});
        let user = json!({"type":"response_item","timestamp":ts+1,
            "payload":{"type":"message","role":"user","content":"核对。"}});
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

    fn text(&self, flags: &[&str], args: Value) -> String {
        let cli = self.cli(&[INBOX, flags].concat());
        let rpc = self.rpc("engram_inbox", args).unwrap();
        assert_eq!(rpc["isError"], false);
        assert_eq!(
            rpc["content"][0]["text"].as_str().unwrap().trim_end(),
            cli.trim_end()
        );
        cli
    }

    fn reject(&self, id: &str, flags: &[&str]) {
        let out = self.run(&[INBOX, &["--item", id], flags].concat());
        assert!(!out.status.success(), "{flags:?} {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("item"),
            "{out:?}"
        );
    }
}

fn id(report: &Value) -> &str {
    assert_eq!(report["items"].as_array().unwrap().len(), 1, "{report}");
    report["items"][0]["item_id"].as_str().unwrap()
}

#[test]
fn a_summary_id_opens_exactly_the_original_verified_history() {
    let a = Archive::new();
    a.session("start", CWD, 0, RETRY);
    a.session(
        "finish",
        CWD,
        10,
        "FernDesk 自动启动尚未验证。FernDesk 断线重连验证通过。",
    );
    a.cli(&["build"]);
    let verified = a.inbox(&["--state", "verified"]);
    let key = id(&verified);
    let summary = a.text(
        &["--summary", "--view", "all"],
        json!({"cwd":CWD,"summary":true,"view":"all"}),
    );
    assert!(summary.contains(key));
    assert!(!a.cli(&[INBOX, &["--view", "all"]].concat()).contains(key));
    assert!(a
        .text(
            &["--view", "all", "--show-ids"],
            json!({"cwd":CWD,"view":"all","show_ids":true})
        )
        .contains(key));

    let detail = a.inbox(&["--item", key]);
    assert_eq!(id(&detail), key);
    assert_eq!(detail["items"][0]["status"], "verified");
    assert_eq!(detail["items"][0]["evidence"], json!([0, 1]));
    let stats = &detail["items"][0]["evidence_stats"];
    assert_eq!(stats["total"], 2);
    assert_eq!(stats["sessions"], 2);
    assert_eq!(stats["omitted"], 0);
    assert_eq!(
        detail["detail"],
        json!({"offset":0,"shown":2,"remaining":0})
    );
    assert_eq!(detail["events"], verified["events"]);
    let text = a.text(&["--item", key], json!({"cwd":CWD,"item":key}));
    assert!(text.contains(key) && text.contains("有验证通过记录"));
    for event in detail["events"].as_array().unwrap() {
        let at = event["reference"].as_str().unwrap();
        let session = event["session_id"].as_str().unwrap();
        assert!(text.contains(at) && text.contains(session));
        let opened = a.cli(&["show", session, "--at", at]);
        assert!(opened.contains("已校验") && opened.contains(event["text"].as_str().unwrap()));
    }
    a.reject(key, &["--view", "active"]);
    a.reject(key, &["--state", "pending"]);
}

#[test]
fn compact_previews_keep_full_revision_ids_and_resolvable_quotes() {
    let a = Archive::new();
    a.session("retry", CWD, 0, RETRY);
    a.session("pass", CWD, 10, "FernDesk 断线重连验证通过。");
    a.session(
        "pending",
        CWD,
        20,
        "FernDesk 自动启动后恢复上次退出前打开的工作区及其全部窗口并在断网后重新连接服务器时保留用户本地编辑的所有离线文档和未发送消息的功能尚未验证。",
    );
    a.cli(&["build"]);
    let full = a.inbox(&["--view", "all"]);
    let flags = &["--view", "all", "--compact"];
    let compact = a.inbox(flags);
    let text = a.text(flags, json!({"cwd":CWD,"view":"all","compact":true}));
    assert_eq!(compact["coverage"]["compact"], true);
    assert_eq!(
        compact["coverage"]["by_status"],
        full["coverage"]["by_status"]
    );
    assert_eq!(compact["events"].as_array().unwrap().len(), 2);
    let items = compact["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    for (i, item) in items.iter().enumerate() {
        let original = &full["items"][i];
        assert!(original.get("preview").is_none());
        assert_eq!(item["item_id"], original["item_id"]);
        assert_eq!(item["status"], original["status"]);
        let key = item["item_id"].as_str().unwrap();
        let preview = item["preview"].as_str().unwrap();
        assert!(text.contains(key) && text.contains(preview));
        assert_eq!(item["evidence"].as_array().unwrap().len(), 1);
        let event = &compact["events"][item["evidence"][0].as_u64().unwrap() as usize];
        let detail = a.inbox(&["--item", key]);
        let history = detail["events"].as_array().unwrap();
        assert_eq!(history.last().unwrap(), event);
        let stats = &item["evidence_stats"];
        assert_eq!(stats["total"], history.len());
        assert_eq!(stats["omitted"], history.len() - 1);
        if item["status"] == "verified" {
            assert_eq!(history.len(), 2);
            assert_eq!(event["session_id"], "codex:pass");
            assert!(text.contains("有验证通过记录") && !text.contains(RETRY));
        } else {
            let quote = event["text"].as_str().unwrap();
            assert!(quote.chars().count() > 64);
            assert_eq!(
                preview.trim_end_matches('…'),
                quote.chars().take(64).collect::<String>()
            );
            assert!(!text.contains(quote));
            let opened = a.cli(&[
                "show",
                "codex:pending",
                "--at",
                event["reference"].as_str().unwrap(),
            ]);
            assert!(opened.contains("已校验") && opened.contains(quote));
        }
    }
}

#[test]
fn compact_review_previews_the_trigger_even_when_it_sorts_before_the_old_mark() {
    let a = Archive::new();
    a.session("first", CWD, 0, RETRY);
    a.cli(&["build"]);
    let ignored = a.inbox(&["--ignore", id(&a.inbox(&[]))]);
    let marks = a.0.path().join("kb/_system/inbox.json");
    let saved = fs::read(&marks).unwrap();
    a.session("aaa", CWD, 0, "FernDesk 断线重连测试失败。");
    a.cli(&["build"]);
    let summary = a.inbox(&["--view", "review", "--summary"]);
    let flags = &["--view", "review", "--compact", "--show-ids"];
    let compact = a.inbox(flags);
    assert_eq!(id(&compact), id(&summary));
    assert_eq!(compact["events"], summary["events"]);
    assert_eq!(compact["events"][0]["session_id"], "codex:aaa");
    let item = &compact["items"][0];
    assert_eq!(item["preview"], compact["events"][0]["text"]);
    assert_eq!(item["personal"], ignored["personal"]);
    assert_eq!(item["needs_review"], true);
    assert_eq!(item["review_reason"], "new_pending");
    let text = a.text(
        flags,
        json!({"cwd":CWD,"view":"review","compact":true,"show_ids":true}),
    );
    assert!(text.contains("已忽略") && text.contains("需复查") && text.contains(id(&compact)));
    assert_eq!(fs::read(marks).unwrap(), saved);
}

#[test]
fn query_on_an_older_failure_preserves_the_verified_history_and_scope() {
    let a = Archive::new();
    a.session("retry", CWD, 0, RETRY);
    a.session(
        "pass",
        CWD,
        10,
        "FernDesk 断线重连验证通过。FernDesk 自动启动尚未验证。",
    );
    a.session("outside", OTHER, 20, RETRY);
    a.cli(&["build"]);
    let original = a.inbox(&["--state", "verified"]);
    let key = id(&original);
    let query = "验证失败";
    let full = a.inbox(&["--query", query]);
    assert_eq!(id(&full), key);
    assert_eq!(full["coverage"]["view"], "all");
    assert_eq!(full["coverage"]["matching_evidence"], 1);
    assert_eq!(full["items"][0]["matching_evidence"], 1);
    assert_eq!(full["items"][0]["status"], "verified");
    let mut events = full["events"].clone();
    let hit = events[0]
        .as_object_mut()
        .unwrap()
        .remove("query_match")
        .unwrap();
    assert_eq!(events, original["events"]);
    let fragment = hit["text"].as_str().unwrap();
    assert!(fragment.contains(query));
    let opened = a.cli(&[
        "show",
        "codex:retry",
        "--at",
        hit["reference"].as_str().unwrap(),
    ]);
    assert!(opened.contains("已校验") && opened.contains(fragment));
    let text = a.text(&["--query", query], json!({"cwd":CWD,"query":query}));
    assert!(text.contains(key) && text.contains("有验证通过记录") && text.contains(query));
    assert!(!text.contains("codex:outside"));
    let detail = a.inbox(&["--query", query, "--item", key]);
    assert_eq!(detail["events"], full["events"]);
    for mode in ["--summary", "--compact"] {
        let sample = a.inbox(&["--query", query, mode]);
        assert_eq!(id(&sample), key);
        assert_eq!(sample["items"][0]["status"], "verified");
        assert_eq!(sample["items"][0]["evidence_stats"]["total"], 2);
        assert_eq!(sample["events"], json!([full["events"][0]]));
    }
    for filter in [["--view", "active"], ["--state", "pending"]] {
        assert_eq!(
            a.inbox(&["--query", query, filter[0], filter[1]])["items"],
            json!([])
        );
    }
}

#[test]
fn query_is_literal_and_counts_each_matching_quote_once_without_changing_marks() {
    let a = Archive::new();
    a.session(
        "literal",
        CWD,
        0,
        "FernDesk [v2] 同步至 FernDesk [v2] 验证失败。",
    );
    a.session("other", CWD, 10, "FernDesk v 离线启动尚未验证。");
    a.cli(&["build"]);
    let query = "  fErNdEsK [V2]  ";
    let hit = a.inbox(&["--query", query]);
    let key = id(&hit);
    assert_eq!(hit["coverage"]["matching_evidence"], 1);
    assert_eq!(hit["items"][0]["matching_evidence"], 1);
    assert_eq!(hit["events"][0]["session_id"], "codex:literal");
    a.inbox(&["--ignore", key]);
    let path = a.0.path().join("kb/_system/inbox.json");
    let saved = fs::read(&path).unwrap();
    let text = a.text(
        &["--query", query, "--compact"],
        json!({"cwd":CWD,"query":query,"compact":true}),
    );
    assert!(text.contains(key) && text.contains("已忽略") && text.contains("FernDesk [v2]"));
    assert_eq!(
        a.inbox(&["--query", query, "--view", "active"])["items"],
        json!([])
    );
    let none = a.inbox(&["--query", ".*"]);
    assert_eq!(none["coverage"]["matching_evidence"], 0);
    assert_eq!(none["coverage"]["marked_items"], 0);
    assert_eq!(none["items"], json!([]));
    assert_eq!(none["events"], json!([]));
    assert_eq!(fs::read(path).unwrap(), saved);
}

#[test]
fn all_terms_match_unordered_literals_once_and_keep_the_whole_revision() {
    let a = Archive::new();
    a.session("old", CWD, 0, "FernDesk [v2] 真机断线重连验证失败。");
    a.session("new", CWD, 10, "FernDesk [v2] 真机断线重连验证通过。");
    a.session("near", CWD, 20, "FernDesk v 真机断线重连验证失败。");
    a.cli(&["build"]);
    let original = a.inbox(&["--state", "verified"]);
    let key = id(&original);
    let phrase = a.inbox(&["--query", "真机 验证"]);
    assert!(phrase["coverage"].get("all_terms").is_none());
    assert_eq!(phrase["items"], json!([]));
    let text = a.text(
        &["--query", "真机 验证", "--all-terms"],
        json!({"cwd":CWD,"query":"真机 验证","all_terms":true}),
    );
    assert!(text.contains(key) && text.contains("FernDesk v 真机断线重连"));
    // Reversed order, a full-width space, repeated terms and literal brackets.
    let query = "验证失败\u{3000}[V2]  feRnDesk 真机 FERNDESK";
    let flags = &["--query", query, "--all-terms"];
    let matches = a.inbox(flags);
    assert_eq!(id(&matches), key);
    assert_eq!(matches["coverage"]["all_terms"], true);
    assert_eq!(matches["coverage"]["matching_evidence"], 1);
    assert_eq!(matches["items"][0]["matching_evidence"], 1);
    assert_eq!(matches["items"][0]["status"], "verified");
    let mut events = matches["events"].clone();
    assert!(events[0]
        .as_object_mut()
        .unwrap()
        .remove("query_match")
        .is_some());
    assert_eq!(events, original["events"]);
    let detail = a.inbox(&[&flags[..], &["--item", key]].concat());
    assert_eq!(detail["events"], matches["events"]);
    let compact = a.text(
        &[&flags[..], &["--compact"]].concat(),
        json!({"cwd":CWD,"query":query,"all_terms":true,"compact":true}),
    );
    assert!(compact.contains(key) && compact.contains("[v2]") && compact.contains("验证失败"));
    let single = a.inbox(&["--query", "[v2]", "--all-terms"]);
    assert_eq!(id(&single), key);
    assert_eq!(single["coverage"]["matching_evidence"], 2);
    let active = a.inbox(&[&flags[..], &["--view", "active"]].concat());
    assert_eq!(active["coverage"]["empty"]["reason"], "filtered");
}

#[test]
fn all_terms_never_join_distinct_sentences_or_messages_of_the_same_item() {
    let a = Archive::new();
    a.session(
        "same",
        CWD,
        0,
        "FernDesk 断线重连验证失败。FernDesk 断线重连验证通过。",
    );
    a.session("before", CWD, 10, "FernDesk 自动启动验证失败。");
    a.session("after", CWD, 20, "FernDesk 自动启动验证通过。");
    a.cli(&["build"]);
    let original = a.inbox(&["--view", "all"]);
    let items = original["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items
        .iter()
        .all(|i| i["evidence"].as_array().unwrap().len() == 2));
    let none = a.inbox(&["--query", "失败 通过", "--all-terms", "--summary"]);
    assert_eq!(none["coverage"]["all_terms"], true);
    assert_eq!(none["coverage"]["matching_evidence"], 0);
    assert_eq!(none["coverage"]["empty"]["reason"], "no_match");
    assert_eq!(
        none["coverage"]["empty"]["terms"],
        json!({"reason":"split_evidence","total":2,"matched":2,"missing_positions":[]})
    );
    assert_eq!(none["items"], json!([]));
    assert_eq!(none["events"], json!([]));
    for args in [json!({"cwd":CWD}), json!({"cwd":CWD,"query":"失败 通过"})] {
        let mut explicit = args.clone();
        explicit["all_terms"] = json!(false);
        assert_eq!(
            a.rpc("engram_inbox", args).unwrap(),
            a.rpc("engram_inbox", explicit).unwrap()
        );
    }
    for file in ["inbox.json", "inbox-checkpoints.json"] {
        assert!(!a.0.path().join("kb/_system").join(file).exists());
    }
}

#[test]
fn any_term_records_first_input_positions_once_per_quote_and_keeps_one_item() {
    let a = Archive::new();
    a.session("old", CWD, 0, "FernDesk [v2] 真机验证失败。");
    a.session("new", CWD, 10, "FernDesk [v2] 真机验证通过。");
    a.session("near", CWD, 20, "FernDesk v 自动启动尚未验证。");
    a.cli(&["build"]);
    let original = a.inbox(&["--state", "verified"]);
    assert!(original["coverage"].get("term_counts").is_none());
    let key = id(&original);
    // Input order differs from source order. A case variant takes no new slot.
    let query = "失败\u{3000}[V2] [v2] 通过 真机";
    let flags = &["--query", query, "--any-term"];
    let report = a.inbox(flags);
    assert_eq!(id(&report), key);
    assert_eq!(report["coverage"]["any_term"], true);
    assert!(report["coverage"].get("all_terms").is_none());
    assert_eq!(report["coverage"]["matching_evidence"], 2);
    assert_eq!(report["items"][0]["matching_evidence"], 2);
    assert_eq!(report["items"][0]["status"], "verified");
    let mut events = report["events"].clone();
    for (i, positions) in [[1, 2, 5], [2, 4, 5]].iter().enumerate() {
        let hit = events[i]
            .as_object_mut()
            .unwrap()
            .remove("query_match")
            .unwrap();
        assert_eq!(hit["term_positions"], json!(positions));
    }
    assert_eq!(events, original["events"]);
    let text = a.text(
        flags,
        json!({"cwd":CWD,"query":query,"any_term":true,"all_terms":false}),
    );
    assert!(text.contains(key) && !text.contains("codex:near"));
    for flags in [
        &["--query", "[v2]"][..],
        &["--query", "[v2] 真机", "--all-terms"],
    ] {
        let strict = a.inbox(flags);
        assert_eq!(id(&strict), key);
        assert!(strict["coverage"].get("any_term").is_none());
        assert!(strict["coverage"].get("term_counts").is_none());
        assert!(strict["events"][0]["query_match"]
            .get("term_positions")
            .is_none());
    }
}

#[test]
fn any_term_counts_separate_matching_items_and_quotes_from_the_previews_shown() {
    let a = Archive::new();
    a.session("old", CWD, 0, RETRY);
    a.session("pass", CWD, 10, "FernDesk 断线重连验证通过。");
    a.session("other", CWD, 20, "FernDesk 与 FernDesk 离线同步验证失败。");
    a.cli(&["build"]);
    let flags = &[
        "--query",
        "fErNDesk\u{3000}FERNDESK 失败 通过 MissingWord",
        "--any-term",
    ];
    let full = a.inbox(flags);
    assert_eq!(full["coverage"]["total_items"], 2);
    assert_eq!(full["coverage"]["matching_evidence"], 3);
    let count = |position: usize, items: usize, evidence: usize| {
        json!({
            "position":position,"items":items,"evidence":evidence,
            "shown_items":items,"shown_evidence":evidence
        })
    };
    let totals = json!([
        count(1, 2, 3),
        count(3, 2, 2),
        count(4, 1, 1),
        count(5, 0, 0)
    ]);
    assert_eq!(full["coverage"]["term_counts"], totals);
    let verified = a.inbox(&["--state", "verified"]);
    let detail = a.inbox(&[&flags[..], &["--item", id(&verified)]].concat());
    assert_eq!(
        detail["coverage"]["term_counts"],
        json!([
            count(1, 1, 2),
            count(3, 1, 1),
            count(4, 1, 1),
            count(5, 0, 0)
        ])
    );

    for mode in ["--summary", "--compact"] {
        let sample = a.inbox(&[&flags[..], &[mode]].concat());
        let events = sample["events"].as_array().unwrap();
        assert!(!events.is_empty() && events.len() < 3);
        assert_eq!(events.len(), sample["items"].as_array().unwrap().len());
        // Count directly from the selected quotes, independent of which
        // representative was preferred for each item.
        let mut expected = totals.clone();
        for (i, word) in ["ferndesk", "失败", "通过", "missingword"]
            .iter()
            .enumerate()
        {
            let shown = events
                .iter()
                .filter(|e| e["text"].as_str().unwrap().to_lowercase().contains(*word))
                .count();
            expected[i]["shown_items"] = json!(shown);
            expected[i]["shown_evidence"] = json!(shown);
        }
        assert_eq!(sample["coverage"]["term_counts"], expected);
    }
}

#[test]
fn any_term_summary_adds_one_visible_quote_for_two_unrepresented_words() {
    let a = Archive::new();
    a.session("rare", CWD, 0, "QuartzNote 低电量蓝牙配对验证失败。");
    a.session("common", CWD, 10, RETRY);
    a.session("newer", CWD, 20, "FernDesk 自动启动尚未验证。");
    a.session("latest", CWD, 30, "FernDesk 离线同步验证失败。");
    a.cli(&["build"]);
    let rare = a.inbox(&["--query", "低电量"]);
    let key = id(&rare);
    let query = "FernDesk 低电量 蓝牙";
    let flags = &[
        "--query",
        query,
        "--any-term",
        "--summary",
        "--view",
        "active",
    ];
    let args = json!({"cwd":CWD,"query":query,"any_term":true,"summary":true,"view":"active"});
    let report = a.inbox(flags);
    assert_eq!(report["coverage"]["by_status"], json!({"pending":4}));
    assert_eq!(report["summary"]["added_for_terms"], 1);
    assert!(report["summary"].get("unshown_terms").is_none());
    assert!(report["summary"].get("suggested_max_tokens").is_none());
    assert_eq!(report["summary"]["shown_items"], 2);
    assert_eq!(report["summary"]["omitted_items"], 2);
    assert_eq!(report["items"].as_array().unwrap().len(), 2);
    assert_ne!(report["items"][0]["item_id"], report["items"][1]["item_id"]);
    let events = report["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    let extra = events
        .iter()
        .find(|e| e["session_id"] == "codex:rare")
        .unwrap();
    assert_eq!(extra["reference"], rare["events"][0]["reference"]);
    assert_eq!(extra["query_match"]["term_positions"], json!([2, 3]));
    assert_eq!(
        report["coverage"]["term_counts"],
        json!([
            {"position":1,"items":3,"evidence":3,"shown_items":1,"shown_evidence":1},
            {"position":2,"items":1,"evidence":1,"shown_items":1,"shown_evidence":1},
            {"position":3,"items":1,"evidence":1,"shown_items":1,"shown_evidence":1}
        ])
    );
    let text = a.text(flags, args.clone());
    assert!(text.contains(key) && text.contains("低电量蓝牙配对"));

    a.inbox(&["--ignore", key]);
    let visible = a.inbox(flags);
    assert_eq!(visible["summary"]["added_for_terms"], 0);
    assert!(visible["summary"].get("unshown_terms").is_none());
    assert!(visible["summary"].get("suggested_max_tokens").is_none());
    assert_eq!(visible["summary"]["shown_items"], 1);
    assert_eq!(visible["summary"]["omitted_items"], 2);
    for i in [1, 2] {
        let count = &visible["coverage"]["term_counts"][i];
        assert_eq!(count["items"], 0);
        assert_eq!(count["shown_evidence"], 0);
    }
    for output in [a.text(flags, args), visible.to_string()] {
        assert!(
            !output.contains(key)
                && !output.contains("QuartzNote")
                && !output.contains("codex:rare")
        );
    }
}

#[test]
fn any_term_summary_does_not_repeat_a_selected_item_to_cover_a_second_quote() {
    let a = Archive::new();
    a.session("old", CWD, 0, RETRY);
    a.session("pass", CWD, 10, "FernDesk 断线重连验证通过。");
    a.cli(&["build"]);
    let query = "失败 通过 失败 通过 PrivateNeedle 重连验证通过 重连验证失败";
    let flags = &["--query", query, "--any-term", "--summary"];
    let sample = a.inbox(flags);
    assert_eq!(sample["summary"]["added_for_terms"], 0);
    assert_eq!(sample["summary"]["shown_items"], 1);
    assert_eq!(sample["summary"]["omitted_items"], 0);
    assert_eq!(sample["items"][0]["status"], "verified");
    assert_eq!(sample["items"][0]["evidence"], json!([0]));
    assert_eq!(sample["events"].as_array().unwrap().len(), 1);
    let quote = sample["events"][0]["text"].as_str().unwrap();
    for (i, word) in ["失败", "通过"].iter().enumerate() {
        let count = &sample["coverage"]["term_counts"][i];
        let shown = usize::from(quote.contains(*word));
        assert_eq!(count["items"], 1);
        assert_eq!(count["evidence"], 1);
        assert_eq!(count["shown_items"], shown);
        assert_eq!(count["shown_evidence"], shown);
    }
    let (positions, withheld) = if quote.contains("失败") {
        ([2, 6], "重连验证通过")
    } else {
        ([1, 7], "重连验证失败")
    };
    let missing = sample["summary"]["unshown_terms"].as_array().unwrap();
    assert_eq!(missing.len(), 2);
    assert!(sample["summary"].get("suggested_max_tokens").is_none());
    let text = a.text(
        flags,
        json!({"cwd":CWD,"query":query,"any_term":true,"summary":true}),
    );
    assert!(text.contains("同一事项"));
    let key = missing[0]["item_id"].as_str().unwrap();
    assert_eq!(key, id(&sample));
    assert!(text.contains(&format!("--item {key}")));
    for (term, position) in missing.iter().zip(positions) {
        assert_eq!(term["position"], position);
        assert_eq!(term["reason"], "other_evidence");
        assert_eq!(term["item_id"], key);
        assert!(text.contains(&format!("#{position}")));
    }
    let history = a.inbox(&["--query", query, "--any-term", "--item", key]);
    assert_eq!(id(&history), key);
    let original = history["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["text"].as_str().unwrap().contains(withheld))
        .unwrap();
    assert_eq!(original["query_match"]["term_positions"], json!(positions));
    for output in [text, sample.to_string()] {
        assert!(
            !output.contains("PrivateNeedle") && !output.contains(withheld),
            "{output}"
        );
    }
    // The explicit switch must not broaden a subsequent phrase query.
    let plain = a.text(
        &["--summary", "--query", query],
        json!({"cwd":CWD,"query":query,"summary":true}),
    );
    assert!(!plain.contains("FernDesk"));
    for flags in [
        &["--summary"][..],
        &["--summary", "--query", "断线"],
        &["--summary", "--query", "断线 验证", "--all-terms"],
    ] {
        let strict = a.inbox(flags);
        assert!(strict["summary"].get("added_for_terms").is_none());
        assert!(strict["summary"].get("unshown_terms").is_none());
        assert!(strict["summary"].get("suggested_max_tokens").is_none());
    }
}

#[test]
fn summary_budget_hint_restores_the_missing_term_without_leaking_hidden_ids() {
    let a = Archive::new();
    a.session(
        "extra",
        CWD,
        0,
        "QuartzNote 蓝牙配对中断后设备重新上线并恢复原有连接时能否保留离线编辑记录的功能尚未验证。",
    );
    a.session("private", CWD, 10, "QuartzNote 私人草稿蓝牙验证失败。");
    a.session("latest", CWD, 20, RETRY);
    a.cli(&["build"]);
    let hidden = a.inbox(&["--query", "私人草稿"]);
    a.inbox(&["--ignore", id(&hidden)]);
    let query = "FernDesk 蓝牙";
    let scope = &["--query", query, "--any-term", "--view", "active"][..];
    let summary = |budget: u64| {
        a.inbox(&[scope, &["--summary", "--max-tokens", &budget.to_string()]].concat())
    };
    // Leave enough room for the suggestion, but not a second complete citation.
    let budget = summary(1)["min_tokens"].as_u64().unwrap() + 60;
    let small = summary(budget);
    let first = id(&small);
    let gap = &small["summary"]["unshown_terms"][0];
    assert_eq!(gap["reason"], "budget");
    assert_eq!(gap["position"], 2);
    let key = gap["item_id"].as_str().unwrap();
    let history = a.inbox(&[scope, &["--item", key]].concat());
    assert_eq!(id(&history), key);
    assert_eq!(history["events"][0]["session_id"], "codex:extra");
    assert_eq!(
        history["events"][0]["query_match"]["term_positions"],
        json!([2])
    );
    let suggested = small["summary"]["suggested_max_tokens"].as_u64().unwrap();
    assert!(suggested > budget);
    let text = a.text(
        &[scope,&["--summary","--max-tokens",&budget.to_string()]].concat(),
        json!({"cwd":CWD,"query":query,"any_term":true,"view":"active","summary":true,"max_tokens":budget})
    );
    assert!(
        text.contains(&format!("--max-tokens {suggested}")),
        "{text}"
    );
    let retried = summary(suggested);
    assert!(retried["summary"].get("suggested_max_tokens").is_none());
    assert!(retried["summary"].get("unshown_terms").is_none());
    for (i, expected) in [first, key].iter().enumerate() {
        assert!(retried["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["item_id"] == *expected));
        assert_eq!(retried["coverage"]["term_counts"][i]["shown_evidence"], 1);
    }
    for output in [text, small.to_string(), retried.to_string()] {
        assert!(!output.contains(id(&hidden)) && !output.contains("私人草稿"));
    }
}

#[test]
fn any_term_counts_never_include_filtered_matches_or_echo_private_terms() {
    let a = Archive::new();
    a.session("first", CWD, 0, RETRY);
    a.session("secret", CWD, 10, "QuartzNote 私人草稿验证失败。");
    a.cli(&["build"]);
    let draft = a.inbox(&["--query", "QuartzNote"]);
    a.inbox(&["--ignore", id(&draft)]);
    let path = a.0.path().join("kb/_system/inbox.json");
    let saved = fs::read(&path).unwrap();
    for word in ["失败", "UnseenToken"] {
        let query = format!("QuartzNote {word}");
        let flags = &["--query", &query, "--any-term", "--view", "active"];
        let report = a.inbox(flags);
        let n = usize::from(word == "失败");
        assert_eq!(report["coverage"]["total_items"], n);
        assert_eq!(
            report["coverage"]["term_counts"],
            json!([
                {"position":1,"items":0,"evidence":0,"shown_items":0,"shown_evidence":0},
                {"position":2,"items":n,"evidence":n,"shown_items":n,"shown_evidence":n}
            ])
        );
        let text = a.text(
            flags,
            json!({"cwd":CWD,"query":query,"any_term":true,"view":"active"}),
        );
        for output in [text, report.to_string()] {
            for secret in [
                "QuartzNote",
                "UnseenToken",
                "私人草稿",
                "codex:secret",
                id(&draft),
            ] {
                assert!(!output.contains(secret), "{output}");
            }
        }
    }
    let none = a.inbox(&["--query", "UnseenToken", "--any-term"]);
    assert_eq!(none["coverage"]["empty"]["reason"], "no_match");
    assert_eq!(
        none["coverage"]["term_counts"],
        json!([
            {"position":1,"items":0,"evidence":0,"shown_items":0,"shown_evidence":0}
        ])
    );
    assert_eq!(fs::read(path).unwrap(), saved);
}

#[test]
fn only_explicit_any_term_can_select_different_items_from_different_words() {
    let a = Archive::new();
    a.session("fail", CWD, 0, RETRY);
    a.session("pass", CWD, 10, "FernDesk 断线重连验证通过。");
    a.session("other", CWD, 20, "FernDesk 自动启动尚未验证。");
    a.cli(&["build"]);
    let query = "自动启动 失败";
    for flags in [&["--query", query][..], &["--query", query, "--all-terms"]] {
        let strict = a.inbox(flags);
        assert_eq!(strict["items"], json!([]));
        assert_eq!(strict["events"], json!([]));
        assert!(strict["coverage"].get("any_term").is_none());
    }
    for args in [
        json!({"cwd":CWD}),
        json!({"cwd":CWD,"query":query}),
        json!({"cwd":CWD,"query":query,"all_terms":true}),
    ] {
        let mut explicit = args.clone();
        explicit["any_term"] = json!(false);
        assert_eq!(
            a.rpc("engram_inbox", args).unwrap(),
            a.rpc("engram_inbox", explicit).unwrap()
        );
    }
    let report = a.inbox(&["--query", query, "--any-term"]);
    assert_eq!(report["coverage"]["total_items"], 2);
    assert_eq!(report["coverage"]["matching_evidence"], 2);
    assert_eq!(
        report["coverage"]["by_status"],
        json!({"verified":1,"pending":1})
    );
    let events = &report["events"];
    assert_eq!(events[0]["query_match"]["term_positions"], json!([2]));
    assert_eq!(events[1]["session_id"], "codex:pass");
    assert!(events[1].get("query_match").is_none());
    assert_eq!(events[2]["query_match"]["term_positions"], json!([1]));
    let none = a.inbox(&["--query", "落盘 拖动", "--any-term", "--summary"]);
    assert_eq!(none["coverage"]["any_term"], true);
    assert!(none["summary"].get("unshown_terms").is_none());
    assert_eq!(none["coverage"]["empty"]["reason"], "no_match");
    assert!(none["coverage"]["empty"].get("terms").is_none());
    for file in ["inbox.json", "inbox-checkpoints.json"] {
        assert!(!a.0.path().join("kb/_system").join(file).exists());
    }
}

#[test]
fn missing_term_positions_refer_to_the_first_input_occurrence_and_keep_scan_limits() {
    let a = Archive::new();
    a.session("older", CWD, 0, RETRY);
    a.session("latest", CWD, 10, "FernDesk 自动启动尚未验证。");
    a.cli(&["build"]);
    let query = "fernDESK FERNDESK Sable\u{3000}月虹 sable [db] [DB]";
    let flags = &["--query", query, "--all-terms", "--compact"];
    let report = a.inbox(flags);
    assert_eq!(
        report["coverage"]["empty"]["terms"],
        json!({"reason":"some_missing","total":4,"matched":1,"missing_positions":[3,4,6]})
    );
    let text = a.text(
        flags,
        json!({"cwd":CWD,"query":query,"all_terms":true,"compact":true}),
    );
    for output in [text, report.to_string()] {
        let folded = output.to_lowercase();
        for secret in [
            "ferndesk",
            "sable",
            "月虹",
            "[db]",
            "自动启动",
            "i1-",
            "codex:",
        ] {
            assert!(!folded.contains(secret), "{output}");
        }
    }
    let split = &["--query", "断线重连 自动启动", "--all-terms"];
    let all = a.inbox(split);
    assert_eq!(
        all["coverage"]["empty"]["terms"],
        json!({"reason":"split_items","total":2,"matched":2,"missing_positions":[]})
    );
    let limited = a.inbox(&[&split[..], &["--limit", "1"]].concat());
    let empty = &limited["coverage"]["empty"];
    assert_eq!(empty["reason"], "partial_scan");
    assert_eq!(empty["partial"], true);
    assert_eq!(
        empty["terms"],
        json!({"reason":"some_missing","total":2,"matched":1,"missing_positions":[1]})
    );
    for flags in [
        &["--query", "Sable 月虹"][..],
        &["--query", "Sable", "--all-terms"],
        &["--query", "Sable SABLE", "--all-terms"],
    ] {
        let none = a.inbox(flags);
        assert_eq!(none["coverage"]["empty"]["reason"], "no_match");
        assert!(none["coverage"]["empty"].get("terms").is_none());
    }
}

#[test]
fn term_diagnostics_use_only_visible_items_and_never_override_filtered() {
    let a = Archive::new();
    a.session("hidden", CWD, 0, "FernDesk 私人草稿验证失败。");
    a.session("closed", CWD, 10, "FernDesk 冷启动验证通过。");
    a.session("active", CWD, 20, RETRY);
    a.cli(&["build"]);
    let draft = a.inbox(&["--query", "私人草稿"]);
    a.inbox(&["--ignore", id(&draft)]);
    let path = a.0.path().join("kb/_system/inbox.json");
    let saved = fs::read(&path).unwrap();
    let query = "私人草稿 冷启动";
    let flags = &[
        "--query",
        query,
        "--all-terms",
        "--view",
        "active",
        "--summary",
    ];
    let visible = a.inbox(flags);
    assert_eq!(
        visible["coverage"]["empty"]["terms"],
        json!({"reason":"none_found","total":2,"matched":0,"missing_positions":[1,2]})
    );
    let text = a.text(
        flags,
        json!({"cwd":CWD,"query":query,"all_terms":true,"view":"active","summary":true}),
    );
    for output in [text, visible.to_string()] {
        for private in ["私人草稿", "冷启动", "FernDesk", id(&draft), "codex:hidden"] {
            assert!(!output.contains(private), "{output}");
        }
    }
    let verified = a.inbox(&["--query", query, "--all-terms", "--state", "verified"]);
    assert_eq!(
        verified["coverage"]["empty"]["terms"],
        json!({"reason":"some_missing","total":2,"matched":1,"missing_positions":[1]})
    );
    let filtered = a.inbox(&["--query", "草稿 失败", "--all-terms", "--view", "active"]);
    let empty = &filtered["coverage"]["empty"];
    assert_eq!(empty["reason"], "filtered");
    assert_eq!(empty["excluded_by_view"], 1);
    assert!(empty.get("terms").is_none());
    assert_eq!(fs::read(path).unwrap(), saved);
}

#[test]
fn empty_query_results_count_filtered_items_without_disclosing_their_content() {
    let a = Archive::new();
    a.session("retry", CWD, 0, RETRY);
    a.session(
        "latest",
        CWD,
        10,
        "FernDesk 断线重连验证通过。FernDesk 私人草稿验证失败。",
    );
    a.cli(&["build"]);
    let pending = a.inbox(&["--state", "pending"]);
    a.inbox(&["--ignore", id(&pending)]);
    let marks = a.0.path().join("kb/_system/inbox.json");
    let saved = fs::read(&marks).unwrap();
    let query = "fErNdEsK";
    let all = a.inbox(&["--query", query]);
    assert_eq!(all["coverage"]["matching_evidence"], 3);
    assert_eq!(all["coverage"]["total_items"], 2);
    assert!(all["coverage"].get("empty").is_none());
    let flags = &["--query", query, "--view", "active", "--compact"];
    let filtered = a.inbox(flags);
    assert_eq!(filtered["items"], json!([]));
    assert_eq!(filtered["events"], json!([]));
    assert_eq!(
        filtered["coverage"]["empty"],
        json!({
            "reason":"filtered","matched_items":2,"excluded_by_state":0,
            "excluded_by_reason":0,"excluded_by_view":2,"partial":false,
        })
    );
    let text = a.text(
        flags,
        json!({"cwd":CWD,"query":query,"view":"active","compact":true}),
    );
    assert!(text.contains("--view"));
    for output in [text, filtered.to_string()] {
        for secret in [query, "私人草稿", "断线重连", "i1-"] {
            assert!(!output.contains(secret), "{output}");
        }
    }
    // The state filter excludes the verified item before the view hides
    // the marked one. An incomplete scan must not obscure either reason.
    let limited = a.inbox(&[&flags[..], &["--state", "pending", "--limit", "1"]].concat());
    assert_eq!(limited["coverage"]["scanned_sessions"], 1);
    assert_eq!(
        limited["coverage"]["empty"],
        json!({
            "reason":"filtered","matched_items":2,"excluded_by_state":1,
            "excluded_by_reason":0,"excluded_by_view":1,"partial":true,
        })
    );
    assert_eq!(a.inbox(&["--query", query]), all);
    assert_eq!(fs::read(marks).unwrap(), saved);
}

#[test]
fn empty_query_results_distinguish_unscanned_history_from_no_match_and_tiny_pages() {
    let a = Archive::new();
    a.session("older", CWD, 0, RETRY);
    a.session("newer", CWD, 10, "FernDesk 自动启动尚未验证。");
    a.cli(&["build"]);
    let query = "断线重连";
    let flags = &["--query", query, "--limit", "1", "--summary"];
    let partial = a.inbox(flags);
    assert_eq!(partial["summary"]["shown_items"], 0);
    assert_eq!(partial["coverage"]["scanned_sessions"], 1);
    assert_eq!(
        partial["coverage"]["empty"],
        json!({
            "reason":"partial_scan","matched_items":0,"excluded_by_state":0,
            "excluded_by_reason":0,"excluded_by_view":0,"partial":true,
        })
    );
    let text = a.text(
        flags,
        json!({"cwd":CWD,"query":query,"limit":1,"summary":true}),
    );
    assert!(!text.contains(query) && (text.contains("--limit") || text.contains("--deep")));
    let missing = "unseen-private-query";
    let none = a.inbox(&["--query", missing]);
    assert_eq!(
        none["coverage"]["empty"],
        json!({
            "reason":"no_match","matched_items":0,"excluded_by_state":0,
            "excluded_by_reason":0,"excluded_by_view":0,"partial":false,
        })
    );
    let text = a.text(&["--query", missing], json!({"cwd":CWD,"query":missing}));
    assert!(!text.contains(missing) && !none.to_string().contains(missing));
    let ordinary = a.inbox(&["--state", "verified"]);
    assert_eq!(ordinary["items"], json!([]));
    assert!(ordinary["coverage"].get("empty").is_none());
    for mode in [&[][..], &["--compact"], &["--summary"]] {
        let tiny = a.inbox(&[&["--query", query, "--max-tokens", "1"][..], mode].concat());
        assert_eq!(tiny["items"], json!([]));
        assert_eq!(tiny["coverage"]["total_items"], 1);
        assert!(tiny["min_tokens"].as_u64().unwrap() > 1);
        assert!(tiny["coverage"].get("empty").is_none());
    }
}

#[test]
fn hidden_items_remain_readable_but_new_evidence_invalidates_the_old_id() {
    let a = Archive::new();
    a.session("first", CWD, 0, RETRY);
    a.cli(&["build"]);
    let original = a.inbox(&[]);
    let old = id(&original);
    a.inbox(&["--limit", "1", "--checkpoint"]);
    a.reject(old, &["--limit", "1", "--since-last"]);
    let mark = a.inbox(&["--ignore", old]);
    let read = || {
        ["inbox.json", "inbox-checkpoints.json"]
            .map(|file| fs::read(a.0.path().join("kb/_system").join(file)).unwrap())
    };
    let saved = read();
    let hidden = a.inbox(&["--item", old]);
    assert_eq!(hidden["items"][0]["hidden"], true);
    assert_eq!(hidden["items"][0]["personal"], mark["personal"]);
    assert_eq!(hidden["events"], original["events"]);
    assert!(a
        .text(&["--item", old], json!({"cwd":CWD,"item":old}))
        .contains("已忽略"));
    assert_eq!(id(&a.inbox(&["--view", "marked", "--item", old])), old);
    a.reject(old, &["--view", "active"]);

    a.session("again", CWD, 10, RETRY);
    a.session("tip", CWD, 20, "FernDesk 自动启动尚未验证。");
    a.cli(&["build"]);
    a.reject(old, &[]);
    assert_eq!(
        a.rpc("engram_inbox", json!({"cwd":CWD,"item":old}))
            .unwrap()["isError"],
        true
    );
    let options = &["--limit", "1", "--catch-up", "--reason", "new_pending"][..];
    let summary = a.inbox(&[options, &["--summary"]].concat());
    let key = id(&summary);
    assert_ne!(key, old);
    let current = a.inbox(&[options, &["--item", key, "--state", "pending"]].concat());
    assert_eq!(id(&current), key);
    assert_eq!(current["items"][0]["change_reason"], "new_pending");
    assert_eq!(current["items"][0]["needs_review"], true);
    assert_eq!(current["events"][0]["since_checkpoint"], false);
    assert_eq!(current["events"][1]["since_checkpoint"], true);
    a.reject(key, &["--limit", "1", "--since-last"]);
    a.reject(key, &["--limit", "1", "--catch-up", "--reason", "due"]);
    assert_eq!(read(), saved);
}

#[test]
fn ids_are_scoped_to_the_effective_project_even_after_rebinding() {
    let a = Archive::new();
    a.session("local", CWD, 0, RETRY);
    a.session("twin", OTHER, 10, RETRY);
    a.cli(&["build"]);
    let first = a.inbox(&[]);
    let key = id(&first);
    let out = a.run(&["inbox", "--cwd", OTHER, "--item", key]);
    assert!(!out.status.success());
    let rpc = a
        .rpc("engram_inbox", json!({"cwd":OTHER,"item":key}))
        .unwrap();
    assert_eq!(rpc["isError"], true);
    assert!(!rpc.to_string().contains(RETRY));
    a.cli(&["workspace", "bind", "codex:local", "--cwd", OTHER]);
    a.reject(key, &[]);
    let moved: Value = serde_json::from_str(&a.cli(&["inbox", "--cwd", OTHER, "--json"])).unwrap();
    assert_ne!(id(&moved), key);
    assert_eq!(moved["events"].as_array().unwrap().len(), 2);
}

#[test]
fn item_parameters_are_read_only_and_exclusive_to_inbox() {
    let a = Archive::new();
    a.session("start", CWD, 0, RETRY);
    a.cli(&["build"]);
    let list = a.inbox(&[]);
    let key = id(&list);
    for options in [
        &["--item", "invalid"][..],
        &["--item", key, "--summary"],
        &["--item", key, "--check", key],
        &["--item", key, "--checkpoint"],
        &["--show-ids", "--ignore", key],
        &["--show-ids", "--undo-checkpoint"],
        &["--compact", "--summary"],
        &["--compact", "--item", key],
        &["--compact", "--ignore", key],
        &["--compact", "--checkpoint"],
        &["--query", "验证", "--check", key],
        &["--query", "验证", "--checkpoint"],
        &["--query", "断线 验证", "--all-terms", "--ignore", key],
        &["--query", "断线 验证", "--all-terms", "--checkpoint"],
        &["--query", "断线 验证", "--any-term", "--ignore", key],
        &["--query", "断线 验证", "--any-term", "--checkpoint"],
    ] {
        let out = a.run(&[INBOX, options].concat());
        assert_eq!(out.status.code(), Some(2), "{options:?} {out:?}");
    }
    let limit = "验".repeat(128);
    assert_eq!(a.inbox(&["--query", &limit])["items"], json!([]));
    for query in [
        "",
        "   ",
        "验证\n失败",
        "验证\u{2028}失败",
        "验证\u{2029}失败",
        &"验".repeat(129),
    ] {
        let out = a.run(&[INBOX, &["--query", query]].concat());
        assert!(!out.status.success(), "{query:?} {out:?}");
    }
    let listed = handle_rpc_checked(&a.1, a.1.kb_root.as_ref(), "tools/list", &json!({})).unwrap();
    for tool in listed["tools"].as_array().unwrap() {
        let fields = &tool["inputSchema"]["properties"];
        if tool["name"] == "engram_inbox" {
            assert_eq!(fields["item"]["type"], "string");
            assert_eq!(fields["show_ids"]["type"], "boolean");
            assert_eq!(fields["compact"]["type"], "boolean");
            assert_eq!(tool["annotations"]["readOnlyHint"], false);
        } else {
            assert!(fields.get("item").is_none() && fields.get("show_ids").is_none());
            assert!(fields.get("compact").is_none());
        }
    }
    for args in [
        json!({"cwd":CWD,"item":"invalid"}),
        json!({"cwd":CWD,"item":true}),
        json!({"cwd":CWD,"item":null}),
        json!({"cwd":CWD,"item":key,"check":key}),
        json!({"cwd":CWD,"item":key,"summary":true}),
        json!({"cwd":CWD,"show_ids":"true"}),
        json!({"cwd":CWD,"show_ids":null}),
        json!({"cwd":CWD,"show_ids":true,"checkpoint":true}),
        json!({"cwd":CWD,"compact":"true"}),
        json!({"cwd":CWD,"compact":null}),
        json!({"cwd":CWD,"compact":true,"summary":true}),
        json!({"cwd":CWD,"compact":true,"item":key}),
        json!({"cwd":CWD,"compact":true,"ignore":key}),
    ] {
        assert_eq!(a.rpc("engram_inbox", args).unwrap_err().code, -32602);
    }
    for name in ["engram_context", "engram_decisions"] {
        for args in [
            json!({"cwd":CWD,"query":"FernDesk","item":key}),
            json!({"cwd":CWD,"query":"FernDesk","show_ids":true}),
            json!({"cwd":CWD,"query":"FernDesk","compact":true}),
        ] {
            assert_eq!(a.rpc(name, args).unwrap_err().code, -32602);
        }
    }
    for file in ["inbox.json", "inbox-checkpoints.json"] {
        assert!(!a.0.path().join("kb/_system").join(file).exists());
    }
}

#[test]
fn long_history_pages_keep_the_final_outcome_and_every_original_reference() {
    let a = Archive::new();
    for i in 0..16 {
        a.session(&format!("retry-{i}"), CWD, 2 * i, RETRY);
    }
    a.session("pass", CWD, 40, "FernDesk 断线重连验证通过。");
    a.cli(&["build"]);
    let full = a.inbox(&["--view", "all", "--max-tokens", "12000"]);
    let key = id(&full);
    let expected = full["events"].as_array().unwrap();
    assert_eq!(expected.len(), 17);
    let mut cursor = None::<String>;
    let mut seen = 0;
    let mut pages = 0;
    loop {
        let mut flags = vec!["--item", key];
        let mut args = json!({"cwd":CWD,"item":key});
        if let Some(c) = &cursor {
            flags.extend(["--cursor", c]);
            args["cursor"] = json!(c);
        }
        // An insufficient budget must never consume the next event.
        let tiny = a.inbox(&[&flags[..], &["--max-tokens", "1"]].concat());
        assert_eq!(tiny["items"], json!([]));
        assert_eq!(tiny["events"], json!([]));
        assert_eq!(
            tiny["detail"],
            json!({"offset":seen,"shown":0,"remaining":17-seen})
        );
        assert!(tiny.get("next_cursor").is_none());
        let minimum = tiny["min_tokens"].as_u64().unwrap();
        let budget = if pages < 2 { minimum } else { 500 };
        let tokens = budget.to_string();
        flags.extend(["--max-tokens", &tokens]);
        args["max_tokens"] = json!(budget);
        let page = a.inbox(&flags);
        let text = a.text(&flags, args);
        let events = page["events"].as_array().unwrap();
        assert!(!events.is_empty());
        let end = seen + events.len();
        assert_eq!(events, &expected[seen..end]);
        assert_eq!(
            page["detail"],
            json!({"offset":seen,"shown":events.len(),"remaining":17-end})
        );
        assert_eq!(id(&page), key);
        let item = &page["items"][0];
        assert_eq!(item["status"], "verified");
        assert_eq!(
            item["evidence"],
            json!((0..events.len()).collect::<Vec<_>>())
        );
        let stats = &item["evidence_stats"];
        assert_eq!(stats["total"], 17);
        assert_eq!(stats["omitted"], 17 - events.len());
        assert_eq!(stats["repeat_failures"], 15);
        assert!(text.contains("有验证通过记录") && text.contains(key));
        for ev in events {
            assert!(text.contains(ev["reference"].as_str().unwrap()));
        }
        seen = end;
        pages += 1;
        let Some(next) = page["next_cursor"].as_str() else {
            break;
        };
        assert!(text.contains(next));
        if pages == 1 {
            assert!(!a
                .run(&[INBOX, &["--view", "all", "--cursor", next]].concat())
                .status
                .success());
            assert!(!a
                .run(&[INBOX, &["--item", key, "--limit", "23", "--cursor", next]].concat())
                .status
                .success());
        }
        cursor = Some(next.to_owned());
    }
    assert!(pages > 2);
    assert_eq!(seen, expected.len());
}

#[test]
fn detail_cursors_cannot_switch_items_or_reuse_old_marks() {
    let a = Archive::new();
    for i in 0..12 {
        a.session(
            &format!("run-{i}"),
            CWD,
            2 * i,
            "FernDesk 断线重连验证失败。FernDesk 自动启动验证失败。",
        );
    }
    a.cli(&["build"]);
    let full = a.inbox(&["--max-tokens", "12000"]);
    assert_eq!(full["items"].as_array().unwrap().len(), 2);
    let key = full["items"][0]["item_id"].as_str().unwrap();
    let other = full["items"][1]["item_id"].as_str().unwrap();
    let first = a.inbox(&["--item", key, "--max-tokens", "450"]);
    let cursor = first["next_cursor"].as_str().unwrap();
    let rejected = |id: &str| {
        let out = a.run(&[INBOX, &["--item", id, "--cursor", cursor]].concat());
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("stale cursor"));
    };
    rejected(other);
    a.inbox(&["--check", key]);
    rejected(key);
    let reread = a.inbox(&["--item", key]);
    assert_eq!(reread["items"][0]["personal"]["state"], "checked");
}
