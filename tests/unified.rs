use engram::builder::{has_unindexed_changes, run_build, BuildOptions};
use engram::config::Config;
use engram::extract::est_tokens;
use engram::mcp::{handle_rpc_checked, RpcError};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

struct Archive {
    dir: TempDir,
    cwd: PathBuf,
    cfg: Config,
}

fn session(dir: &Path, id: &str, cwd: &Path, reply: &str) {
    let meta = json!({"type":"session_meta","timestamp":1796083200,
        "payload":{"session_id":id,"cwd":cwd}});
    let prompt = json!({"type":"response_item","timestamp":1796083201,
        "payload":{"type":"message","role":"user","content":"请确认 CedarBoard 的默认值。"}});
    let answer = json!({"type":"response_item","timestamp":1796083202,
        "payload":{"type":"message","role":"assistant","phase":"final_answer","content":reply}});
    fs::write(
        dir.join(format!("sessions/rollout-{id}.jsonl")),
        format!("{meta}\n{prompt}\n{answer}\n"),
    )
    .unwrap();
}

impl Archive {
    fn new(active: bool) -> Self {
        let dir = TempDir::new().unwrap();
        let cwd = dir.path().join("app");
        fs::create_dir(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        fs::create_dir(dir.path().join("sessions")).unwrap();
        session(
            dir.path(),
            "inside",
            &cwd,
            "最终决定，CedarBoard 默认关闭。CedarBoard 真机重启尚未验证。",
        );
        session(
            dir.path(),
            "outside",
            &cwd.with_file_name("app-extra"),
            "最终决定，CedarBoard 默认开启。CedarBoard 真机重启 outside_only 尚未验证。",
        );
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":dir.path().join("kb"),"sources_only":true,
            "sources":[{"agent":"codex","root":dir.path().join("sessions")}],
            "workspace_aliases":{"cedar":[cwd]},
            "gate":{"min_sessions":if active {1}else{100},"min_compression":0,"min_payoff":0}
        }))
        .unwrap();
        cfg.save(Some(&dir.path().join("config.json"))).unwrap();
        let build = run_build(&cfg, Path::new(&cfg.kb_root), &BuildOptions::default()).unwrap();
        assert_eq!(build.gate.status, if active { "active" } else { "dormant" });
        Self { dir, cwd, cfg }
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(&self.cwd)
            .arg("--config")
            .arg(self.dir.path().join("config.json"))
            .args(args)
            .output()
            .unwrap()
    }

    fn call(&self, args: Value) -> Result<Value, RpcError> {
        handle_rpc_checked(
            &self.cfg,
            self.cfg.kb_root.as_ref(),
            "tools/call",
            &json!({"name":"engram_recall","arguments":args}),
        )
    }

    fn text(&self, args: Value) -> String {
        let out = self.call(args).unwrap();
        assert_ne!(out["isError"], true, "{out}");
        out["content"][0]["text"].as_str().unwrap().to_owned()
    }
}

#[test]
fn bilingual_questions_and_explicit_overrides_choose_one_scoped_route() {
    let a = Archive::new(true);
    for (query, intent, expected, marker) in [
        ("", "auto", "resume", "默认关闭"),
        ("继续上次的工作", "auto", "resume", "默认关闭"),
        ("Resume work", "auto", "resume", "默认关闭"),
        ("为什么选择 CedarBoard？", "auto", "decisions", "默认关闭"),
        ("Why CedarBoard?", "auto", "decisions", "默认关闭"),
        (
            "CedarBoard 后来改成了什么？",
            "auto",
            "decisions",
            "默认关闭",
        ),
        (
            "CedarBoard 上次验证结果怎么样？",
            "auto",
            "decisions",
            "默认关闭",
        ),
        ("Out of memory", "auto", "search", "历史检索"),
        ("还有什么没做？", "auto", "inbox", "真机重启"),
        ("Open tasks", "auto", "inbox", "真机重启"),
        ("真机重启", "auto", "search", "真机重启"),
        ("CedarBoard", "auto", "search", "CedarBoard"),
        ("CedarBoard", "resume", "resume", "默认关闭"),
        ("CedarBoard", "decisions", "decisions", "默认关闭"),
        ("真机", "inbox", "inbox", "真机重启"),
        ("CedarBoard", "search", "search", "CedarBoard"),
        ("待办", "search", "search", "历史检索"),
        ("todo_cache", "auto", "search", "历史检索"),
    ] {
        let mut args = vec!["recall", "--json"];
        let mut params = json!({"cwd":"cedar"});
        if !query.is_empty() {
            args.push(query);
            params["query"] = json!(query);
        }
        if intent != "auto" {
            args.extend(["--intent", intent]);
            params["intent"] = json!(intent);
        }
        let out = a.cli(&args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["intent"], expected, "{query}");
        let text = a.text(params);
        assert_eq!(answer["text"], text, "{query}");
        assert!(text.contains(marker), "{query}: {text}");
        assert!(
            !text.contains("outside_only")
                && !text.contains("默认开启")
                && !text.contains("codex:outside"),
            "{text}"
        );
    }
}

#[test]
fn all_routes_respect_tiny_budgets_and_never_broaden_empty_results() {
    let a = Archive::new(true);
    for intent in ["resume", "decisions", "inbox", "search", "reflect"] {
        let miss = a.text(json!({"cwd":a.cwd,"query":"outside_only","intent":intent}));
        assert!(
            !miss.contains("codex:outside") && !miss.contains("默认开启"),
            "{miss}"
        );
        for budget in [1, 12, 40, 120, 500] {
            let text = a.text(
                json!({"cwd":a.cwd,"intent":intent,"query":"CedarBoard","max_tokens":budget}),
            );
            assert!(
                !text.is_empty() && est_tokens(&text) <= budget,
                "{intent} {budget}: {text}"
            );
        }
        let bad = json!({"cwd":a.cwd,"intent":intent,"query":"真机 不匹配","any_term":true});
        assert_eq!(a.call(bad).unwrap_err().code, -32602);
    }
    // A missing phrase stays missing, even though the dedicated inbox can
    // retrieve the same evidence when the user explicitly opts into any term.
    for args in [
        json!({"cwd":a.cwd,"query":"待办 真机 不匹配"}),
        json!({"cwd":a.cwd,"intent":"inbox","query":"真机 不匹配"}),
    ] {
        let text = a.text(args);
        assert!(
            text.contains("未命中") && !text.contains("真机重启"),
            "{text}"
        );
    }
    let any = a.cli(&["inbox", "--query", "真机 不匹配", "--any-term", "--summary"]);
    assert!(
        any.status.success() && String::from_utf8_lossy(&any.stdout).contains("真机重启"),
        "{any:?}"
    );
}

#[test]
fn dormant_gate_blocks_all_routes_unless_explicitly_overridden() {
    let a = Archive::new(false);
    for intent in ["auto", "resume", "decisions", "inbox", "search", "reflect"] {
        let blocked = a.cli(&["recall", "CedarBoard", "--intent", intent, "--json"]);
        assert_eq!(blocked.status.code(), Some(3));
        let result: Value = serde_json::from_slice(&blocked.stdout).unwrap();
        assert_eq!(result["status"], "dormant");
        let message = a.text(json!({"cwd":a.cwd,"query":"CedarBoard","intent":intent}));
        assert!(
            message.contains("[dormant]") && !message.contains("默认关闭"),
            "{message}"
        );
    }
    let forced = a.cli(&["recall", "--force-gate"]);
    assert!(forced.status.success());
    let text = a.text(json!({"cwd":"cedar","force_gate":true}));
    assert!(text.contains("默认关闭"), "{text}");
    assert_eq!(
        text.trim_end(),
        String::from_utf8_lossy(&forced.stdout).trim_end()
    );
}

#[test]
fn invalid_requests_are_rejected_before_any_dormant_refresh() {
    let a = Archive::new(false);
    session(
        a.dir.path(),
        "pending",
        &a.cwd,
        "CedarBoard 有未索引的会话。",
    );
    let pending = || has_unindexed_changes(&a.cfg, a.cfg.kb_root.as_ref()).unwrap();
    assert!(pending());
    for params in [
        json!({}),
        json!({"cwd":" "}),
        json!({"cwd":"."}),
        json!({"cwd":"./app"}),
        json!({"cwd":"undeclared"}),
        json!({"cwd":"cedar","intent":"missing"}),
        json!({"cwd":"cedar","intent":"decisions"}),
        json!({"cwd":"cedar","intent":"reflect"}),
        json!({"cwd":"cedar","intent":"reflect","query":"a","role":"prompt"}),
        json!({"cwd":"cedar","query":"为什么？"}),
        json!({"cwd":"cedar","intent":"search","query":" "}),
        json!({"cwd":"cedar","query":false}),
        json!({"cwd":"cedar","query":"a".repeat(513)}),
        json!({"cwd":"cedar","intent":"inbox","query":"测".repeat(129)}),
        json!({"cwd":"cedar","max_tokens":0}),
        json!({"cwd":"cedar","force_gate":"true"}),
        json!({"cwd":"cedar","any_term":false}),
    ] {
        assert_eq!(a.call(params.clone()).unwrap_err().code, -32602, "{params}");
    }
    for args in [
        &["recall", "--intent", "decisions"][..],
        &["recall", "--intent", "search"],
        &["recall", "--intent", "reflect"],
        &["recall", "--intent", "invalid"],
        &["recall", "--max-tokens", "0"],
        &["recall", "待办", "--any-term"],
    ] {
        let output = a.cli(args);
        assert!(
            !output.status.success() && output.status.code() != Some(3),
            "{args:?}"
        );
    }
    assert!(pending());
}

#[test]
fn measured_recall_is_scoped_signed_and_suppresses_only_current_text() {
    let a = Archive::new(true);
    let first = a.cli(&["recall", "CedarBoard", "--measure"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first: Value = serde_json::from_slice(&first.stdout).unwrap();
    let usage = &first["usage"];
    let digest = usage["fingerprint"].as_str().unwrap();
    let text = first["text"].as_str().unwrap();
    assert!(text.contains("默认关闭"));
    assert_eq!(usage["returned_tokens"], est_tokens(text));
    assert_eq!(usage["sessions"], 1);
    assert_eq!(
        usage["net_tokens"].as_i64().unwrap(),
        usage["archive_tokens"].as_i64().unwrap() - est_tokens(text) as i64 - 900
    );
    assert!(usage["net_tokens"].as_i64().unwrap() < 0);
    assert_eq!(usage["unchanged"], false);
    let repeat = a
        .call(json!({"cwd":a.cwd,"query":"CedarBoard","if_known":digest}))
        .unwrap();
    assert_eq!(repeat["_meta"]["engram"]["unchanged"], true, "{repeat}");
    assert!(!repeat.to_string().contains("默认关闭"));
    assert_eq!(repeat["_meta"]["engram"]["archive_tokens"], 0);
    assert_eq!(repeat["_meta"]["engram"]["full_tokens"], est_tokens(text));
    let invalid = a.call(json!({"cwd":a.cwd,"if_known":"bad"})).unwrap_err();
    assert_eq!(invalid.code, -32602);
    session(
        a.dir.path(),
        "inside",
        &a.cwd,
        "更正，CedarBoard 默认启用，之前的结论作废。",
    );
    // Even a second identical lookup cannot hide an outstanding freshness notice.
    let stale = a
        .call(json!({"cwd":a.cwd,"query":"CedarBoard","measure":true}))
        .unwrap();
    let stale_repeat=a.call(json!({"cwd":a.cwd,"query":"CedarBoard","if_known":stale["_meta"]["engram"]["fingerprint"]})).unwrap();
    assert_eq!(stale_repeat["_meta"]["engram"]["unchanged"], false);
    assert!(stale_repeat["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("未索引"));
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    let change = a
        .call(json!({"cwd":a.cwd,"query":"CedarBoard","if_known":digest}))
        .unwrap();
    assert_eq!(change["_meta"]["engram"]["unchanged"], false);
    assert!(change["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("默认启用"));
    assert!(!change.to_string().contains("outside_only"));
}

#[test]
fn savings_counts_distinct_sources_and_every_lookup_without_recording_queries() {
    let a = Archive::new(true);
    let output = a.cli(&[
        "savings",
        "--query",
        "CedarBoard",
        "--query",
        "CedarBoard",
        "--query",
        "no_such_match_ZZ",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let totals: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(totals["calls"], 3);
    assert_eq!(totals["repeats"], 1);
    assert_eq!(totals["sessions"], 1);
    assert_eq!(totals["overhead_tokens"], 2700);
    assert_eq!(
        totals["net_tokens"].as_i64().unwrap(),
        totals["archive_tokens"].as_i64().unwrap()
            - totals["returned_tokens"].as_i64().unwrap()
            - 2700
    );
    assert!(!totals.to_string().contains("CedarBoard"));
    assert!(!totals.to_string().contains("outside_only"));
    let dormant = Archive::new(false);
    assert_eq!(dormant.cli(&["savings"]).status.code(), Some(3));
}

#[test]
fn measured_context_matches_default_and_respects_project_and_budget() {
    let a = Archive::new(true);
    for brief in [false, true] {
        let call = |args: Value| {
            handle_rpc_checked(
                &a.cfg,
                a.cfg.kb_root.as_ref(),
                "tools/call",
                &json!({"name":"engram_context","arguments":args}),
            )
        };
        let mut args = json!({"cwd":a.cwd,"brief":brief,"max_tokens":600});
        let plain = call(args.clone()).unwrap();
        assert!(plain.get("_meta").is_none());
        args["measure"] = true.into();
        let first = call(args.clone()).unwrap();
        assert_eq!(first["content"], plain["content"]);
        let meta = &first["_meta"]["engram"];
        assert_eq!(meta["sessions"], 1, "{first}");
        assert_eq!(meta["archive_by_agent"]["codex"], meta["archive_tokens"]);
        assert!(meta["returned_tokens"].as_u64().unwrap() <= 600);
        args["if_known"] = meta["fingerprint"].clone();
        let repeat = call(args.clone()).unwrap();
        assert_eq!(repeat["_meta"]["engram"]["unchanged"], true);
        args["cwd"] = json!(a.cwd.with_file_name("app-extra"));
        assert_eq!(
            call(args.clone()).unwrap()["_meta"]["engram"]["unchanged"],
            false
        );
        args["max_tokens"] = 1.into();
        let tiny = call(args.clone()).unwrap();
        assert_eq!(tiny["_meta"]["engram"]["sessions"], 0);
        assert!(tiny["_meta"]["engram"]["returned_tokens"].as_u64().unwrap() <= 1);
        args["if_known"] = Value::Null;
        assert_eq!(call(args).unwrap_err().code, -32602);
    }
}

#[test]
fn request_plan_is_advisory_and_does_not_wake_a_dormant_archive() {
    let a = Archive::new(false);
    session(a.dir.path(), "newer", &a.cwd, "新增记录不应被索引。");
    for (q, action) in [
        ("将以下文字翻译成英文", "skip"),
        ("帮我查上次的决定", "lookup"),
        ("我后来把 MangoRefresh 的刷新周期改成了什么？", "lookup"),
        ("我后来把 MangoRefresh 改成了多少？", "lookup"),
        ("CedarBoard", "check_context"),
        ("继续上次的工作", "lookup"),
    ] {
        let out = a.cli(&["recall", q, "--plan"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(plan["action"], action);
        assert!(plan.get("text").is_none());
    }
    assert!(has_unindexed_changes(&a.cfg, Path::new(&a.cfg.kb_root)).unwrap());
}

#[test]
fn known_answer_is_bound_to_resolved_alias_roots_even_for_identical_misses() {
    let mut a = Archive::new(true);
    let args = json!({"cwd":"cedar","query":"MissingSymbol001","measure":true});
    let first = a.call(args.clone()).unwrap();
    let mut args = args;
    args["if_known"] = first["_meta"]["engram"]["fingerprint"].clone();
    assert_eq!(
        a.call(args.clone()).unwrap()["_meta"]["engram"]["unchanged"],
        true
    );
    let old = a.cwd.display().to_string();
    let new = a.cwd.with_file_name("app-extra").display().to_string();
    for roots in [vec![new.clone()], vec![old, new]] {
        a.cfg.workspace_aliases.insert("cedar".to_owned(), roots);
        let result = a.call(args.clone()).unwrap();
        assert_eq!(result["content"], first["content"]);
        assert_eq!(result["_meta"]["engram"]["unchanged"], false);
    }
}

#[test]
fn measured_search_counts_partial_quotes_but_not_the_heading() {
    let a = Archive::new(true);
    let partial = a
        .call(json!({"cwd":"cedar","query":"CedarBoard","measure":true,"max_tokens":45}))
        .unwrap();
    let body = partial["content"][0]["text"].as_str().unwrap();
    assert!(
        body.contains("最终决定") && !body.contains("尚未验证"),
        "{body}"
    );
    assert_eq!(partial["_meta"]["engram"]["sessions"], 1);
    session(a.dir.path(), "inside", &a.cwd, "search");
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    let heading=a.call(json!({"cwd":"cedar","query":"search","intent":"search","measure":true,"max_tokens":10})).unwrap();
    assert!(heading["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("search"));
    assert_eq!(heading["_meta"]["engram"]["sessions"], 0);
}

/// Use a synthetic identifier that the output redactor masks. The stored
/// session still has its original identity for a distinct-source lookup.
fn masked_session() -> (Archive, String, u64) {
    let mut a = Archive::new(true);
    a.cwd = a.cwd.join("metered");
    fs::create_dir(&a.cwd).unwrap();
    let id = format!("sk-{}", "Abc120XyZ".repeat(4));
    session(
        a.dir.path(),
        &id,
        &a.cwd,
        "最终决定，IndigoCache 保留 12 个月。",
    );
    let kb = Path::new(&a.cfg.kb_root);
    run_build(&a.cfg, kb, &BuildOptions::default()).unwrap();
    let db = rusqlite::Connection::open_with_flags(
        kb.join("_system/engram.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let tokens = db
        .query_row(
            "SELECT tokens FROM sessions WHERE canonical_id=?1",
            [format!("codex:{id}")],
            |row| row.get(0),
        )
        .unwrap();
    assert!(tokens > 0);
    (a, id, tokens)
}

#[test]
fn masked_session_context_search_and_decisions_preserve_evidence_and_metering() {
    let (a, id, tokens) = masked_session();
    for (tool, flags, mut params) in [
        (
            "recall",
            vec!["--intent", "reflect"],
            json!({"intent":"reflect"}),
        ),
        (
            "recall",
            vec!["--rewrite", "IndigoCache"],
            json!({"rewrites":["IndigoCache"]}),
        ),
        (
            "recall",
            vec!["--intent", "decisions"],
            json!({"intent":"decisions"}),
        ),
        ("context", vec![], json!({})),
        ("context", vec!["--brief"], json!({"brief":true})),
        (
            "recall",
            vec!["--intent", "search"],
            json!({"intent":"search"}),
        ),
    ] {
        let rewrite = params.get("rewrites").is_some();
        let query = if rewrite {
            "存储时长"
        } else {
            "IndigoCache"
        };
        let cli = |options: &[&str]| {
            let out = a.cli(&[&[tool, query][..], &flags, options].concat());
            assert!(
                out.status.success(),
                "{tool} {flags:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!String::from_utf8_lossy(&out.stdout).contains(&id));
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        };
        let mcp = |args: &Value| {
            let out = handle_rpc_checked(
                &a.cfg,
                a.cfg.kb_root.as_ref(),
                "tools/call",
                &json!({"name":format!("engram_{tool}"),"arguments":args}),
            )
            .unwrap();
            assert_ne!(out["isError"], true);
            assert!(!out.to_string().contains(&id));
            out
        };
        params["cwd"] = json!(a.cwd);
        params["query"] = json!(query);
        let plain = mcp(&params);
        let first = cli(&["--measure"]);
        let text = first["text"].as_str().unwrap();
        assert!(text.contains("IndigoCache"));
        assert_eq!(text.contains("补充检索"), rewrite);
        assert!(text.contains("@engram-"), "{text}");
        let usage = &first["usage"];
        assert_eq!(usage["sessions"], 1);
        assert_eq!(usage["archive_tokens"], tokens);
        assert_eq!(usage["returned_tokens"], est_tokens(text));
        params["measure"] = json!(true);
        let measured = mcp(&params);
        assert_eq!(measured["content"], plain["content"]);
        assert_eq!(measured["content"][0]["text"], text);
        assert_eq!(&measured["_meta"]["engram"], usage);
        let digest = usage["fingerprint"].as_str().unwrap();
        let repeat = cli(&["--if-known", digest]);
        assert_eq!(repeat["usage"]["unchanged"], true);
        assert_eq!(repeat["usage"]["sessions"], 0);
        params.as_object_mut().unwrap().remove("measure");
        params["if_known"] = json!(digest);
        let known = mcp(&params);
        assert_eq!(known["_meta"]["engram"], repeat["usage"]);
        assert_eq!(known["content"][0]["text"], repeat["text"]);
    }
}

#[test]
fn masked_session_savings_counts_the_source_once_across_queries() {
    let (a, id, tokens) = masked_session();
    let out = a.cli(&[
        "savings",
        "--query",
        "IndigoCache",
        "--query",
        "IndigoCache",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&id));
    let replay: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(replay["sessions"], 1);
    assert_eq!(replay["archive_tokens"], tokens);
    assert_eq!(replay["archive_by_agent"]["codex"], tokens);
    assert_eq!(replay["repeats"], 1);
}

#[test]
fn masked_session_distinct_sources_with_the_same_mask_count_separately() {
    let (a, first, _) = masked_session();
    let second = format!("sk-{}", "Wxy987JkL".repeat(4));
    session(
        a.dir.path(),
        &second,
        &a.cwd,
        "最终决定，IndigoCache 改为保留 24 个月。",
    );
    let kb = Path::new(&a.cfg.kb_root);
    run_build(&a.cfg, kb, &BuildOptions::default()).unwrap();
    let get = |flag: &str| {
        let out = a.cli(&["context", "IndigoCache", flag]);
        assert!(out.status.success());
        for id in [&first, &second] {
            assert!(!String::from_utf8_lossy(&out.stdout).contains(id));
        }
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let report = get("--json");
    let sources = report["sessions"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    assert!(sources[0]["session_id"].is_string());
    let mask = |id: &str| engram::redact::Redactor::redact_inplace(&format!("codex:{id}"));
    assert_eq!(mask(&first), mask(&second));
    assert_ne!(sources[0]["session_id"], sources[1]["session_id"]);
    let brief = a.cli(&["context", "IndigoCache", "--brief", "--json"]);
    let data: Value = serde_json::from_slice(&brief.stdout).unwrap();
    let items = data["items"].as_array().unwrap();
    for i in 0..2 {
        let id = sources[i]["session_id"].as_str().unwrap();
        let item = items.iter().find(|v| v["session_id"] == id).unwrap();
        let at = item["reference"].as_str().unwrap();
        assert!(a.cli(&["show", id, "--at", at]).status.success());
        let wrong = sources[1 - i]["session_id"].as_str().unwrap();
        assert!(!a.cli(&["show", wrong, "--at", at]).status.success());
    }
    let result = get("--measure");
    assert_eq!(result["usage"]["sessions"], 2);
    let db = rusqlite::Connection::open_with_flags(
        kb.join("_system/engram.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let total: u64 = db
        .query_row(
            "SELECT sum(tokens) FROM sessions WHERE canonical_id IN (?1, ?2)",
            [format!("codex:{first}"), format!("codex:{second}")],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(result["usage"]["archive_tokens"], total);
}

#[test]
fn inbox_summary_counts_returned_text_without_charging_full_archives() {
    let a = Archive::new(true);
    let out = a.cli(&["recall", "真机", "--intent", "inbox", "--measure"]);
    assert!(out.status.success());
    let cli: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mcp = a
        .call(json!({"cwd":a.cwd,"intent":"inbox","query":"真机","measure":true}))
        .unwrap();
    let text = cli["text"].as_str().unwrap();
    assert!(text.contains("真机重启"), "{text}");
    assert_eq!(mcp["content"][0]["text"], text);
    assert_eq!(mcp["_meta"]["engram"], cli["usage"]);
    assert_eq!(cli["usage"]["sessions"], 0);
    assert_eq!(cli["usage"]["archive_tokens"], 0);
    assert_eq!(cli["usage"]["returned_tokens"], est_tokens(text));
}

#[test]
fn masked_session_decision_references_reopen_without_serializing_private_ids() {
    let (a, id, _) = masked_session();
    let kb = Path::new(&a.cfg.kb_root);
    let opts = engram::recall::SearchOptions {
        cwd: Some(a.cwd.to_string_lossy().into_owned()),
        query: "IndigoCache".into(),
        ..Default::default()
    };
    let report = engram::recall::decision_page(&a.cfg, kb, &opts, 1200, false, None).unwrap();
    assert!(!report.events.is_empty());
    assert!(!serde_json::to_string(&report).unwrap().contains(&id));
    let db = engram::db::Database::open_readonly(kb).unwrap();
    assert_eq!(
        report.verified_references(&db).unwrap(),
        report.events.len()
    );
}

#[test]
fn masked_session_public_reference_round_trips_in_cli_and_mcp() {
    let (a, secret, _) = masked_session();
    let json = |args: &[&str]| {
        let out = a.cli(args);
        assert!(out.status.success());
        assert!(!String::from_utf8_lossy(&out.stdout).contains(&secret));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let brief = json(&["context", "IndigoCache", "--brief", "--json"]);
    let item = &brief["items"][0];
    let id = item["session_id"].as_str().unwrap();
    let at = item["reference"].as_str().unwrap();
    let shown = a.cli(&["show", id, "--at", at]);
    assert!(
        shown.status.success(),
        "public ID must reopen its own citation"
    );
    let text = String::from_utf8(shown.stdout).unwrap();
    assert!(text.contains("IndigoCache") && text.contains(id) && !text.contains(&secret));
    let response = handle_rpc_checked(
        &a.cfg,
        a.cfg.kb_root.as_ref(),
        "tools/call",
        &json!({"name":"engram_show","arguments":{"session_id":id,"at":at}}),
    )
    .unwrap();
    assert_eq!(response["content"][0]["text"], text);
    let plain = a.cli(&["search", "IndigoCache", "--cwd", "."]);
    let body = String::from_utf8(plain.stdout).unwrap();
    assert!(plain.status.success() && body.contains(id) && !body.contains(&secret));
    let upper = format!(
        "@engram-{}",
        id.strip_prefix("@engram-").unwrap().to_ascii_uppercase()
    );
    assert!(a.cli(&["show", &upper, "--at", at]).status.success());
    let search = json(&["search", "IndigoCache", "--json", "--cwd", "."]);
    let hit = &search["hits"][0];
    assert_eq!(hit["canonical_id"], id);
    assert!(a
        .cli(&["show", id, "--at", hit["reference"].as_str().unwrap()])
        .status
        .success());
    for intent in ["search", "decisions"] {
        assert!(a
            .text(json!({"cwd":a.cwd,"query":"IndigoCache","intent":intent}))
            .contains(id));
    }
    assert!(a.cli(&["show", id]).status.success());
    assert!(!a
        .cli(&["show", &id[..id.len() - 1], "--at", at])
        .status
        .success());
    assert!(!a
        .cli(&[
            "show",
            id,
            "--at",
            &format!("{}0000000000000000", &at[..at.len() - 16])
        ])
        .status
        .success());
}

#[test]
fn measured_recall_uses_the_same_fingerprint_for_equivalent_kb_paths() {
    let a = Archive::new(true);
    let first: Value =
        serde_json::from_slice(&a.cli(&["recall", "CedarBoard", "--measure"]).stdout).unwrap();
    let fp = first["usage"]["fingerprint"].as_str().unwrap();
    let kb = Path::new(&a.cfg.kb_root);
    let check = |path: &Path| {
        let out = a.cli(&[
            "--kb",
            path.to_str().unwrap(),
            "recall",
            "CedarBoard",
            "--if-known",
            fp,
        ]);
        assert!(out.status.success());
        let r: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(r["usage"]["unchanged"], true);
        assert_eq!(r["usage"]["fingerprint"], fp);
    };
    check(&kb.join("..").join("kb"));
    #[cfg(unix)]
    {
        let alias = a.dir.path().join("other-name");
        std::os::unix::fs::symlink(kb, &alias).unwrap();
        check(&alias);
    }
    let distinct = a.dir.path().join("second");
    run_build(&a.cfg, &distinct, &BuildOptions::default()).unwrap();
    let out = a.cli(&[
        "--kb",
        distinct.to_str().unwrap(),
        "recall",
        "CedarBoard",
        "--if-known",
        fp,
    ]);
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["text"], first["text"]);
    assert_eq!(r["usage"]["unchanged"], false);
}

#[test]
fn context_cli_and_mcp_keep_field_evidence_and_whole_matches_with_or_without_measurement() {
    let a = Archive::new(true);
    // Separate projects keep each budget independent of the other cases.
    let add = |id: &str, turns: &[&str]| {
        let cwd = a.cwd.with_file_name(id);
        fs::create_dir(&cwd).unwrap();
        let meta = json!({"type":"session_meta","timestamp":1785000000,
            "payload":{"id":id,"cwd":cwd}});
        let mut lines = format!("{meta}\n");
        for (i, message) in turns.iter().enumerate() {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            let row = json!({"type":"response_item","timestamp":1785000001+i,
                "payload":{"type":"message","role":role,"content":message}});
            lines.push_str(&format!("{row}\n"));
        }
        fs::write(
            a.dir.path().join(format!("sessions/rollout-{id}.jsonl")),
            lines,
        )
        .unwrap();
    };
    add(
        "chain",
        &[
            "请检查 ThetaRead 的 timeout/retry。",
            "已检查。",
            "将 timeout 改为 8s。",
            "已改成 8s。",
            "不对，改为 9s。",
            "改为 9s。",
            "把 retry 改为 3。",
            "已调整为 3。",
        ],
    );
    add(
        "mixed",
        &[
            "请检查 ThetaRead 的 readTimeout。",
            "已检查。",
            "将 readTimeout 改为 8s。",
            "收到。",
            "不对，改为 9s。",
        ],
    );
    add(
        "other",
        &[
            "请检查 ThetaRead 的 timeout/retry。",
            "已检查。",
            "将 timeout 改为 8s。",
            "已更新 timeout 为 8s。",
            "把 retry 改为 3。",
            "最终决定更新为 3。",
        ],
    );
    add(
        "a",
        &["请在更新前核对该项的旧值再查看 AtlasBatch", "好的。"],
    );
    run_build(&a.cfg, a.cfg.kb_root.as_ref(), &BuildOptions::default()).unwrap();

    let context = |id: &str, query: &str, budget: usize, brief: bool| {
        let cwd = a.cwd.with_file_name(id);
        let tokens = budget.to_string();
        let mut args = vec![
            "context",
            query,
            "--cwd",
            cwd.to_str().unwrap(),
            "--max-tokens",
            &tokens,
        ];
        if brief {
            args.push("--brief");
        }
        let plain = a.cli(&args);
        assert!(plain.status.success(), "{plain:?}");
        let text = String::from_utf8(plain.stdout).unwrap();
        args.push("--measure");
        let out = a.cli(&args);
        assert!(out.status.success(), "{out:?}");
        let measured: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(measured["text"], text);
        assert_eq!(measured["usage"]["sessions"], 1);
        assert_eq!(measured["usage"]["returned_tokens"], est_tokens(&text));
        assert!(est_tokens(&text) <= budget);
        for measure in [false, true] {
            let result = handle_rpc_checked(
                &a.cfg,
                a.cfg.kb_root.as_ref(),
                "tools/call",
                &json!({"name":"engram_context","arguments":{
                    "cwd":cwd,"query":query,"brief":brief,"max_tokens":budget,"measure":measure
                }}),
            )
            .unwrap();
            assert_ne!(result["isError"], true, "{result}");
            assert_eq!(result["content"][0]["text"], text);
            if measure {
                assert_eq!(result["_meta"]["engram"], measured["usage"]);
            }
        }
        text
    };
    let latest = context("chain", "ThetaRead timeout", 110, false);
    assert!(
        latest.contains("9s") && !latest.contains("改为 3"),
        "{latest}"
    );
    let single = context("other", "ThetaRead 的 timeout", 220, false);
    assert!(
        single.contains("8s") && !single.contains("更新为 3"),
        "{single}"
    );
    for brief in [false, true] {
        let mixed = context("mixed", "ThetaRead 的 readTimeout", 240, brief);
        assert!(mixed.contains("9s"), "{mixed}");
        let symbol = context("a", "AtlasBatch", if brief { 66 } else { 58 }, brief);
        assert!(symbol.contains("AtlasBatch"), "{symbol}");
    }
}

#[test]
fn natural_release_question_cli_and_mcp_recover_the_latest_final_turn() {
    let a = Archive::new(true);
    let file = a.dir.path().join("sessions/rollout-inside.jsonl");
    let mut rows = fs::read_to_string(&file).unwrap();
    for (i, (phase, text)) in [
        ("final_answer", "CedarBoard v8.0.1 已正式发布。"),
        ("final_answer", "更正，CedarBoard v8.0.1 已回滚。"),
        ("commentary", "我会确认 CedarBoard v8.0.1 已正式发布。"),
        ("final_answer", "计划重新发布 CedarBoard v8.0.1。"),
    ]
    .iter()
    .enumerate()
    {
        let row = json!({"type":"response_item","timestamp":1796083210+i,"payload":{
            "type":"message","role":"assistant","phase":phase,"content":text}});
        rows.push_str(&format!("{row}\n"));
    }
    fs::write(file, rows).unwrap();
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    let q = "CedarBoard 8.0.1 最终发布了吗？";
    let out = a.cli(&["recall", q, "--json", "--max-tokens", "300"]);
    assert!(out.status.success());
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    let text = a.text(json!({"cwd":"cedar","query":q,"max_tokens":300}));
    assert_eq!(answer["text"], text);
    assert!(
        text.contains("已回滚") && text.contains("assistant #2 @ char"),
        "{text}"
    );
    assert!(!text.contains("已正式发布"));
    assert!(est_tokens(&text) <= 300);
}

#[test]
fn weak_previews_get_one_scoped_second_chance_without_replacing_good_evidence() {
    let a = Archive::new(true);
    let q = "真机开机出现灰色遮罩，动画停在中间怎么办？";
    let weak = a.text(json!({"cwd":"cedar","query":q}));
    assert!(
        weak.contains("证据不足，可补查一次") && weak.contains("真机重启"),
        "{weak}"
    );
    let args = json!({"cwd":"cedar","query":q,"rewrites":["默认关闭","真机重启"], "measure":true});
    let retry = a.call(args.clone()).unwrap();
    let text = retry["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("补充检索") && text.contains("默认关闭"),
        "{text}"
    );
    assert!(
        !text.contains("outside_only") && !text.contains("默认开启"),
        "{text}"
    );
    assert_eq!(text.matches("codex:inside").count(), 1, "{text}");
    assert_eq!(retry["_meta"]["engram"]["sessions"], 1);
    let output = a.cli(&[
        "recall",
        q,
        "--rewrite",
        "默认关闭",
        "--rewrite",
        "真机重启",
        "--measure",
    ]);
    assert!(output.status.success(), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["text"], text);
    assert_eq!(receipt["usage"], retry["_meta"]["engram"]);
    let mut repeated = args;
    repeated["if_known"] = receipt["usage"]["fingerprint"].clone();
    assert_eq!(
        a.call(repeated).unwrap()["_meta"]["engram"]["unchanged"],
        true
    );
    let exact = a.text(json!({"cwd":"cedar","query":"CedarBoard"}));
    assert!(!exact.contains("证据不足"));
    assert_eq!(
        exact,
        a.text(json!({"cwd":"cedar","query":"CedarBoard","rewrites":["真机重启"]}))
    );
}

#[test]
fn rewrites_keep_symbols_roles_and_project_filters_and_ignore_unsubstantiated_hints() {
    let a = Archive::new(true);
    let lookup = |q: &str, rewrite: &str| {
        a.text(json!({"cwd":"cedar","query":q,"intent":"search","rewrites":[rewrite]}))
    };
    let found = lookup("平板黑屏", "真机重启");
    let second =
        a.text(json!({"cwd":"cedar","query":"平板黑屏","rewrites":["平板黑屏", "真机重启"]}));
    assert!(second.contains("补充检索 #2"), "{second}");
    let attempted = lookup("真机黑屏存储空间", "outside_only");
    assert!(
        attempted.contains("证据不足，补查未果") && !attempted.contains("可补查一次"),
        "{attempted}"
    );
    assert!(
        found.contains("补充检索") && found.contains("assistant #0"),
        "{found}"
    );
    for (query, hint) in [
        ("平板黑屏", "outside_only"),
        ("平板黑屏", "真机 存储 陀螺仪"),
        ("MapleWidget 黑屏", "真机重启"),
        ("MapleWidget v1.2.3 黑屏", "CedarBoard"),
        ("HTTP 503 下载失败", "真机重启"),
        ("错误码 42 提交失败", "默认关闭"),
        ("错误码 0042 和 42", "默认关闭"),
        ("我之前要求平板黑屏", "真机重启"),
    ] {
        let text = lookup(query, hint);
        assert!(
            !text.contains("补充检索") && !text.contains("outside_only"),
            "{text}"
        );
    }
    let filtered =
        a.text(json!({"cwd":"cedar","role":"prompt","query":"平板黑屏","rewrites":["真机重启"]}));
    assert!(
        filtered.contains("未命中") && !filtered.contains("真机重启"),
        "{filtered}"
    );
    for budget in [1, 20, 45, 120] {
        let result = a.call(json!({"cwd":"cedar","query":"平板黑屏","rewrites":["真机重启"],"max_tokens":budget,"measure":true})).unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(!text.is_empty() && est_tokens(text) <= budget, "{text}");
        assert_eq!(
            result["_meta"]["engram"]["sessions"],
            usize::from(text.contains("真机重启")),
            "{text}"
        );
        assert_eq!(
            text.contains("codex:inside"),
            text.contains("真机重启"),
            "{text}"
        );
    }
}

#[test]
fn alternate_wording_cannot_substitute_a_different_file_or_version() {
    let a = Archive::new(true);
    session(
        a.dir.path(),
        "config",
        &a.cwd,
        "test/env.json 的通知权限会随版本 v1.2.3 恢复。",
    );
    run_build(&a.cfg, a.cfg.kb_root.as_ref(), &BuildOptions::default()).unwrap();
    let retry = |query| {
        a.text(json!({"cwd":"cedar","intent":"search","query":query,"rewrites":["通知权限"]}))
    };
    for query in [
        "src/env.json 启动后黑屏",
        "v1.2 启动后黑屏",
        "E7 启动后黑屏",
    ] {
        let text = retry(query);
        assert!(!text.contains("补充检索"), "{query}: {text}");
    }
    for query in ["test/env.json 启动后黑屏", "1.2.3 启动后黑屏"] {
        let text = retry(query);
        assert!(
            text.contains("补充检索") && text.contains("codex:config"),
            "{query}: {text}"
        );
    }
}

#[test]
fn independent_rewrites_preserve_citations_and_count_only_visible_sources() {
    let a = Archive::new(true);
    session(
        a.dir.path(),
        "second",
        &a.cwd,
        "应用热启动后重新检查通知权限。",
    );
    run_build(&a.cfg, a.cfg.kb_root.as_ref(), &BuildOptions::default()).unwrap();
    let params = json!({"cwd":"cedar","intent":"search","query":"再次进入被拦截",
        "rewrites":["真机重启","热启动 通知权限"],"measure":true});
    let result = a.call(params.clone()).unwrap();
    let text = result["content"][0]["text"].as_str().unwrap();
    assert_eq!(result["_meta"]["engram"]["sessions"], 2, "{text}");
    assert!(
        text.contains("codex:inside") && text.contains("codex:second"),
        "{text}"
    );
    for line in text.lines().filter(|s| s.contains(" @ char ")) {
        let fields: Vec<_> = line.split(" · ").collect();
        let opened = a.cli(&["show", fields[1], "--at", fields[2]]);
        assert!(
            opened.status.success() && String::from_utf8_lossy(&opened.stdout).contains("已校验")
        );
    }
    let mut limited = params;
    limited["max_tokens"] = json!(est_tokens(text) - 1);
    let shortened = a.call(limited).unwrap();
    let body = shortened["content"][0]["text"].as_str().unwrap();
    assert_eq!(shortened["_meta"]["engram"]["sessions"], 1, "{body}");
    assert_eq!(body.matches(" @ char ").count(), 1);
}

#[test]
fn invalid_rewrites_never_wake_a_dormant_archive() {
    let a = Archive::new(false);
    session(a.dir.path(), "new", &a.cwd, "测试待索引。");
    for rewrites in [
        json!(null),
        json!("a"),
        json!([]),
        json!([null]),
        json!([" "]),
        json!(["a", "b", "c"]),
        json!(["x".repeat(513)]),
        json!(["ok", false]),
    ] {
        let params = json!({"cwd":"cedar","query":"平板黑屏","rewrites":rewrites});
        assert_eq!(a.call(params.clone()).unwrap_err().code, -32602, "{params}");
    }
    for intent in ["decisions", "resume", "memory", "inbox", "reflect"] {
        let bad = json!({"cwd":"cedar","intent":intent,"query":"真机","rewrites":["重启"]});
        assert_eq!(a.call(bad).unwrap_err().code, -32602);
    }
    for args in [
        &["recall", "--rewrite", "only"][..],
        &["recall", "继续上次", "--rewrite", "only"],
        &["recall", "test", "--rewrite", " "],
        &[
            "recall",
            "test",
            "--rewrite",
            "a",
            "--rewrite",
            "b",
            "--rewrite",
            "c",
        ],
    ] {
        let out = a.cli(args);
        assert!(
            !out.status.success() && out.status.code() != Some(3),
            "{args:?}"
        );
    }
    assert!(has_unindexed_changes(&a.cfg, a.cfg.kb_root.as_ref()).unwrap());
}
