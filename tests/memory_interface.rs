//! All writes require explicit CLI choices. MCP reads only the verified
//! current subset, never the contents of conflicts or historical records.
use chrono::{Local, TimeZone, Utc};
use engram::builder::{run_build, BuildOptions};
use engram::config::Config;
use engram::mcp::{handle_rpc_checked, RpcError};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use tempfile::TempDir;

struct Archive {
    dir: TempDir,
    project: PathBuf,
    cfg: Config,
}

impl Archive {
    fn empty() -> Self {
        let dir = TempDir::new().unwrap();
        #[cfg(unix)]
        let root = dir.path().canonicalize().unwrap();
        #[cfg(not(unix))]
        let root = dir.path().to_owned();
        let project = root.join("reader");
        let other = root.join("reader-old");
        let src = root.join("codex");
        for folder in [&project, &other, &src] {
            fs::create_dir(folder).unwrap();
        }
        let cfg: Config = serde_json::from_value(json!({
            "kb_root":root.join("kb"),"sources_only":true,
            "sources":[{"agent":"codex","root":src}],
            "workspace_aliases":{"reader":[project],"other":[other],"both":[project,other]},
            "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}
        }))
        .unwrap();
        cfg.save(Some(&dir.path().join("config.json"))).unwrap();
        Self { dir, project, cfg }
    }

    fn new() -> Self {
        let a = Self::empty();
        let other = a.project.with_file_name("reader-old");
        let nested = other.join("links/library");
        let src = a.dir.path().join("codex");
        for (id, cwd, preference) in [
            ("alpha", &a.project, "今后 ReaderAlpha 始终保持手动开启。"),
            ("beta", &other, "以后 OtherBeta 必须保持自动开启。"),
            ("gamma", &nested, "今后 OtherNested 默认开启。"),
        ] {
            let turns = [
                json!({"type":"session_meta","timestamp":1765000000,
                    "payload":{"session_id":id,"cwd":cwd}}),
                json!({"type":"response_item","timestamp":1765000001,
                    "payload":{"type":"message","role":"user","content":preference}}),
                json!({"type":"response_item","timestamp":1765000002,
                    "payload":{"type":"message","role":"assistant","phase":"final_answer",
                        "content":"今后 AssistantOnly 始终开启。"}}),
                json!({"type":"response_item","timestamp":1765000003,
                    "payload":{"type":"message","role":"user","content":"这次临时打开 TempToggle。"}}),
            ];
            fs::write(
                src.join(format!("rollout-{id}.jsonl")),
                turns
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n",
            )
            .unwrap();
        }
        let summary = run_build(&a.cfg, a.cfg.kb_root.as_ref(), &BuildOptions::default()).unwrap();
        assert_eq!(summary.gate.status, "active");
        assert_eq!(summary.sessions_total, 3);
        a
    }

    fn prompts(&self, id: &str, turns: &[(Option<i64>, &str)]) {
        let meta = json!({"type":"session_meta", "payload":{"session_id":id,"cwd":self.project}});
        let mut lines = vec![meta.to_string()];
        for (ts, text) in turns {
            lines.push(
                json!({"type":"response_item","timestamp":ts,
                "payload":{"type":"message","role":"user","content":text}})
                .to_string(),
            );
        }
        fs::write(
            self.dir.path().join(format!("codex/rollout-{id}.jsonl")),
            lines.join("\n") + "\n",
        )
        .unwrap();
    }

    fn memory_file(&self) -> PathBuf {
        PathBuf::from(&self.cfg.kb_root).join("_system/memory.json")
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(&self.project)
            .env("HOME", self.dir.path())
            .arg("--config")
            .arg(self.dir.path().join("config.json"))
            .args(args)
            .output()
            .unwrap()
    }

    fn cli(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?} {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn edit(&self, args: &[&str]) -> Value {
        let text = self.cli(&[&["memory"][..], args].concat());
        serde_json::from_str(&text).unwrap()
    }

    fn save_rule(&self, text: &str, id: &str, at: &str) -> Value {
        self.edit(&[
            "add",
            "manual",
            text,
            "--kind",
            "rule",
            "--session",
            id,
            "--at",
            at,
        ])
    }

    fn reject(&self, args: &[&str]) {
        let before = fs::read(self.memory_file()).ok();
        assert!(
            !self.run(&[&["memory"][..], args].concat()).status.success(),
            "{args:?}"
        );
        assert_eq!(fs::read(self.memory_file()).ok(), before);
    }

    fn rpc(&self, args: Value) -> Result<Value, RpcError> {
        handle_rpc_checked(
            &self.cfg,
            self.cfg.kb_root.as_ref(),
            "tools/call",
            &json!({"name":"engram_recall","arguments":args}),
        )
    }

    fn recall(&self, cwd: &str, query: Option<&str>) -> String {
        let mut cli = vec!["recall", "--intent", "memory", "--cwd", cwd];
        let mut args = json!({"cwd":cwd,"intent":"memory"});
        if let Some(q) = query {
            cli.push(q);
            args["query"] = json!(q);
        }
        let text = self.cli(&cli);
        let rpc = self.rpc(args).unwrap();
        assert_eq!(rpc["isError"], false, "{rpc}");
        assert_eq!(
            text.trim_end(),
            rpc["content"][0]["text"].as_str().unwrap().trim_end()
        );
        text
    }

    fn review_messages(&self) -> String {
        let report: Value = serde_json::from_str(&self.cli(&["lint", "--json"])).unwrap();
        report["issues"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|issue| issue["severity"] == "review")
            .map(|issue| issue["message"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[test]
fn suggestions_are_scoped_to_user_messages_and_require_explicit_confirmation() {
    let a = Archive::new();
    let suggestions = a.edit(&["suggest", "--cwd", "reader"]);
    let candidates = suggestions.as_array().unwrap();
    assert_eq!(candidates.len(), 1, "{suggestions}");
    let item = &candidates[0];
    assert_eq!(item["kind"], "rule");
    assert_eq!(item["session_id"], "codex:alpha");
    let at = item["reference"].as_str().unwrap();
    let text = item["text"].as_str().unwrap();
    assert!(text.contains("ReaderAlpha") && at.starts_with("prompt #") && at.contains('~'));
    assert!(a.cli(&["show", "codex:alpha", "--at", at]).contains(text));
    assert_eq!(a.edit(&["list"]), json!([]));
    assert!(!a.memory_file().exists());

    let add = ["add", "matching", text, "--kind", "rule"];
    let source = ["--session", "codex:alpha", "--at", at];
    a.reject(&[&add[..], &source[..2]].concat());
    a.reject(&[&add[..], &source[2..]].concat());
    a.reject(&[&add[..], &source[..], &["--cwd", "other"]].concat());
    let saved = a.edit(&[&add[..], &source[..]].concat());
    assert_eq!(saved["source"]["reference"], at);
    assert_eq!(saved["status"], "active");
    assert_eq!(a.edit(&["suggest"]), json!([]));
    a.edit(&[
        "add",
        "library",
        "Use DeltaBook",
        "--kind",
        "decision",
        "--cwd",
        "reader",
    ]);
    let before = fs::read(a.memory_file()).unwrap();
    let recalled = a.recall("reader", Some("ReaderAlpha"));
    assert!(
        recalled.contains("ReaderAlpha") && !recalled.contains("DeltaBook"),
        "{recalled}"
    );
    assert!(a.recall("reader", None).contains("DeltaBook"));
    assert!(!a
        .recall("reader", Some("ReaderAlpha MissingWord"))
        .contains("ReaderAlpha"));
    assert!(!a.recall("other", None).contains("ReaderAlpha"));
    assert_eq!(a.edit(&["list", "--cwd", "other"]), json!([]));
    let auto: Value = serde_json::from_str(&a.cli(&["recall", "我的偏好", "--json"])).unwrap();
    assert_eq!(auto["intent"], "memory");
    assert!(auto["text"].as_str().unwrap().contains("DeltaBook"));
    assert!(a
        .cli(&["recall", "--intent", "resume"])
        .contains("DeltaBook"));
    for args in [
        json!({"intent":"memory","cwd":"reader","apply":true,"forget":saved["id"]}),
        json!({"intent":"memory","cwd":"reader","text":"NeverWrite"}),
        json!({"intent":"memory","cwd":"reader","any_term":true}),
    ] {
        assert_eq!(a.rpc(args).unwrap_err().code, -32602);
    }
    assert_eq!(fs::read(a.memory_file()).unwrap(), before);
}

const RULE: &str = "今后 DeltaGate 始终保持手动开启。";
const DAY: i64 = 86_400;

fn suggestion<'a>(items: &'a Value, text: &str) -> &'a Value {
    items
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["text"] == text)
        .unwrap_or_else(|| panic!("missing {text} in {items}"))
}

#[test]
fn suggestion_ranking_uses_all_scanned_prompts_before_the_twenty_item_cutoff() {
    let a = Archive::empty();
    let now = Utc::now().timestamp();
    let alt = "今后  DeltaGate 始终保持手动开启！";
    let twice = "以后 IndexCheck 必须开启。";
    a.prompts(
        "one",
        &[
            (Some(now - 5 * DAY), &format!("注意。{RULE}{RULE}")),
            (Some(now - 4 * DAY), RULE),
            (Some(now - 3 * DAY), twice),
        ],
    );
    a.prompts(
        "two",
        &[
            (Some(now - 2 * DAY), alt),
            (Some(now - DAY), twice),
            (Some(now - 600), &format!("> {RULE}")),
            (Some(now - 500), &format!("```\n{RULE}\n```")),
        ],
    );
    let newer: String = (0..21)
        .map(|i| format!("以后 Option{i} 必须开启。\n"))
        .collect();
    a.prompts("newer", &[(Some(now - 300), &newer)]);
    a.cli(&["build", "--quiet"]);

    let items = a.edit(&["suggest"]);
    let rows = items.as_array().unwrap();
    assert_eq!(rows.len(), 20);
    let best = &rows[0];
    assert_eq!(best["kind"], "rule");
    assert_eq!(best["level"], "recommended");
    assert_eq!(best["recurrence_count"], 3);
    assert_eq!(best["session_count"], 2);
    let date = |ts| Local.timestamp_opt(ts, 0).unwrap().date_naive().to_string();
    assert_eq!(best["first_seen"], date(now - 5 * DAY));
    assert_eq!(best["last_seen"], date(now - 2 * DAY));
    assert!(!best["pattern_key"].as_str().unwrap().is_empty());
    assert_eq!(rows[1]["level"], "repeated");
    assert_eq!(rows[1]["text"], twice);
    assert_ne!(rows[1]["pattern_key"], best["pattern_key"]);
    assert!(rows[2..].iter().all(|row| row["level"] == "single"));
    let evidence = best["evidence"].as_array().unwrap();
    assert_eq!(evidence.len(), 3);
    for (days, source, quote) in [
        (5, "codex:one", RULE),
        (4, "codex:one", RULE),
        (2, "codex:two", alt),
    ] {
        let e = evidence
            .iter()
            .find(|e| e["ts"].as_f64() == Some((now - days * DAY) as f64))
            .unwrap();
        assert_eq!(e["session_id"], source);
        assert_eq!(e["text"], quote);
        let at = e["reference"].as_str().unwrap();
        assert!(at.starts_with("prompt #") && at.contains('~'));
        assert!(a.cli(&["show", source, "--at", at]).contains(quote));
    }
    assert!(evidence.iter().any(|e| ["session_id", "reference", "text"]
        .iter()
        .all(|&k| e[k] == best[k])));
    assert_eq!(a.edit(&["suggest", "--cwd", "reader"]), items);
    assert!(!a.memory_file().exists());
}

#[test]
fn promotion_requires_three_dated_prompts_from_two_sessions_inside_the_window() {
    let a = Archive::empty();
    let now = Utc::now().timestamp();
    let undated = "以后 ColdStart 禁止自动刷新。";
    let recent = "以后 GuideMode 必须开启。";
    a.prompts("old", &[(Some(now - 45 * DAY), RULE)]);
    a.prompts(
        "mixed",
        &[
            (Some(now - 45 * DAY), recent),
            (None, RULE),
            (None, undated),
            (Some(now - DAY), recent),
        ],
    );
    a.prompts(
        "other",
        &[
            (Some(now - 4 * DAY), RULE),
            (Some(now - 3 * DAY), RULE),
            (Some(now - 2 * DAY), RULE),
        ],
    );
    a.cli(&["build", "--quiet"]);
    let all = a.edit(&["suggest"]);
    let repeated = suggestion(&all, RULE);
    assert_eq!(repeated["level"], "repeated");
    assert_eq!(repeated["recurrence_count"], 5);
    let unknown = suggestion(&all, undated);
    assert_eq!(unknown.get("first_seen"), Some(&Value::Null));
    assert_eq!(unknown.get("last_seen"), Some(&Value::Null));
    assert_eq!(unknown["evidence"][0].get("ts"), Some(&Value::Null));

    let filtered = a.edit(&["suggest", "--since", "30d"]);
    assert_eq!(filtered.as_array().unwrap().len(), 2);
    let single = suggestion(&filtered, RULE);
    assert_eq!(single["pattern_key"], repeated["pattern_key"]);
    assert_eq!(single["level"], "single");
    assert_eq!(single["recurrence_count"], 3);
    assert_eq!(single["session_count"], 1);
    assert_eq!(suggestion(&filtered, recent)["recurrence_count"], 1);
    assert_eq!(a.edit(&["suggest", "--rules", "--since", "30d"]), json!([]));
    a.reject(&["suggest", "--since", "not-a-date"]);

    // The saved source is outside the filter. Its other copies still have to
    // stay hidden when the user has edited the wording before saving.
    let old = repeated["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["ts"].as_f64() == Some((now - 45 * DAY) as f64))
        .unwrap();
    a.save_rule(
        "保持人工控制",
        old["session_id"].as_str().unwrap(),
        old["reference"].as_str().unwrap(),
    );
    let remaining = a.edit(&["suggest"]);
    assert_eq!(remaining.as_array().unwrap().len(), 2);
    assert!(!remaining.to_string().contains("DeltaGate"));
    let filtered = a.edit(&["suggest", "--since", "30d"]);
    assert_eq!(filtered.as_array().unwrap().len(), 1);
    assert_eq!(filtered[0]["text"], recent);
}

#[test]
fn a_reference_to_the_first_of_two_identical_sentences_suppresses_both() {
    let a = Archive::empty();
    let quote = "ReaderGate 必须开启。";
    a.prompts("double", &[(Some(1765000001), &format!("{quote}{quote}"))]);
    a.cli(&["build", "--quiet"]);
    assert_eq!(
        suggestion(&a.edit(&["suggest"]), quote)["recurrence_count"],
        1
    );
    let search: Value =
        serde_json::from_str(&a.cli(&["search", "ReaderGate", "--role", "prompt", "--json"]))
            .unwrap();
    let at = search["hits"][0]["reference"].as_str().unwrap();
    assert!(at.starts_with("prompt #0 @ char 0~"), "{search}");
    a.save_rule("保持开启", "codex:double", at);
    assert_eq!(a.edit(&["suggest"]), json!([]));
}

#[test]
fn rule_review_only_compares_repeated_constraints_and_never_writes_them() {
    let a = Archive::empty();
    let ts = Utc::now().timestamp() - 2 * DAY;
    let correction = "纠正一下，AtlasGate 改为手动更新。";
    let workflow = "每次完成后请运行测试。";
    let pitfall = "以后注意，强制迁移会导致丢失历史。";
    let text = format!(
        "{RULE}\n{workflow}\n{pitfall}\n{correction}\n以后请用中文回答。\n这次必须打开侧栏。"
    );
    a.prompts("first", &[(Some(ts), &text)]);
    a.prompts(
        "last",
        &[
            (Some(ts + DAY), &text),
            (Some(ts + DAY + 1), "以后必须记录变更。"),
        ],
    );
    a.cli(&["build", "--quiet"]);
    let agents = a.project.join("AGENTS.md");
    let original = format!("# Project\n\n- {RULE}\n");
    fs::write(&agents, &original).unwrap();
    let rules = a.edit(&["suggest", "--rules"]);
    assert_eq!(rules.as_array().unwrap().len(), 4, "{rules}");
    for quote in [RULE, workflow, pitfall, correction] {
        let item = suggestion(&rules, quote);
        assert_eq!(item["session_count"], 2);
        assert_eq!(item["rule"]["target"], "AGENTS.md");
    }
    assert_eq!(rules[0]["rule"]["status"], "not_found");
    let matched = suggestion(&rules, RULE);
    assert_eq!(matched["rule"]["status"], "matched");
    assert_eq!(matched["rule"].get("diff"), Some(&Value::Null));
    let proposal = &suggestion(&rules, correction)["rule"];
    assert_eq!(proposal["status"], "not_found");
    assert!(proposal["diff"].as_str().unwrap().contains(correction));
    assert!(!a.memory_file().exists());

    let saved = a.save_rule(
        RULE,
        matched["session_id"].as_str().unwrap(),
        matched["reference"].as_str().unwrap(),
    );
    a.edit(&["confirm", saved["id"].as_str().unwrap()]);
    let before = fs::read(a.memory_file()).unwrap();
    assert!(!a.edit(&["suggest"]).to_string().contains("DeltaGate"));
    assert!(a.recall("reader", None).contains(RULE));
    assert_eq!(a.edit(&["suggest", "--rules"]), rules);

    let target = ".agents/skills/reader/SKILL.md";
    let path = a.project.join(target);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let content = format!("# Reader\n- {correction}\n");
    fs::write(&path, &content).unwrap();
    let review = a.edit(&["suggest", "--rules", "--target", target]);
    let entry = &suggestion(&review, correction)["rule"];
    assert_eq!(entry["target"], target);
    assert_eq!(entry["status"], "matched");
    assert_eq!(suggestion(&review, RULE)["rule"]["status"], "not_found");
    a.reject(&["suggest", "--target", target]);
    a.reject(&["suggest", "--rules", "--target", "../SKILL.md"]);
    a.reject(&["suggest", "--rules", "--apply"]);
    a.reject(&["suggest", "--rules", "--cwd", "both"]);
    assert_eq!(fs::read_to_string(agents).unwrap(), original);
    assert_eq!(fs::read_to_string(path).unwrap(), content);
    assert_eq!(fs::read(a.memory_file()).unwrap(), before);
}

#[test]
fn technical_constraints_keep_negation_case_versions_and_paths_out_of_other_patterns() {
    let a = Archive::empty();
    let ts = Utc::now().timestamp() - DAY;
    let constraints = [
        "禁止使用 `--cleanup`。",
        "Never use --cleanup automatically.",
        "Never use --CLEANUP automatically.",
        "Always use .",
        "Always use ..",
        "始终保留 Sample 项目目录。",
        "一律使用锁定版本。",
        "以后必须使用 src/Build。",
        "以后必须使用 src/build。",
        "以后必须使用 v1.2。",
        "以后必须使用 v1.3。",
        "以后 Flag 默认关闭。",
        "以后 Flag 默认开启。",
    ];
    let text = format!(
        "{}\n> 引用开头。以后禁止把引用写入规则。\n    以后禁止把代码写入规则。\n以后必须保留 *** 。",
        constraints.join("\n")
    );
    a.prompts(
        "one",
        &[(Some(ts), &text.replace("`--cleanup`", "--cleanup"))],
    );
    a.prompts(
        "two",
        &[
            (Some(ts + 1), &text),
            (Some(ts + 2), "纠正一下，改成蓝色。"),
        ],
    );
    a.cli(&["build", "--quiet"]);
    let items = a.edit(&["suggest", "--rules"]);
    assert_eq!(
        items.as_array().unwrap().len(),
        constraints.len(),
        "{items}"
    );
    for quote in constraints {
        let item = suggestion(&items, quote);
        assert_eq!(item["recurrence_count"], 2);
        assert_eq!(item["level"], "repeated");
        assert!(item["rule"]["diff"].as_str().unwrap().contains(quote));
    }
    assert_eq!(
        a.edit(&["suggest"]).as_array().unwrap().len(),
        constraints.len()
    );
}

#[test]
fn rule_review_respects_current_selection_without_counting_manual_edits() {
    let a = Archive::empty();
    let ts = Utc::now().timestamp() - DAY;
    a.prompts("one", &[(Some(ts), RULE)]);
    a.prompts("two", &[(Some(ts + 1), RULE)]);
    a.cli(&["build", "--quiet"]);
    let review = || a.edit(&["suggest", "--rules"]);
    let initial = review();
    let item = suggestion(&initial, RULE);
    let saved = a.save_rule(
        RULE,
        item["session_id"].as_str().unwrap(),
        item["reference"].as_str().unwrap(),
    );
    let saved_id = saved["id"].as_str().unwrap();
    a.edit(&["revoke", saved_id]);
    assert_eq!(review(), json!([]));
    a.edit(&["confirm", saved_id]);
    assert_eq!(review(), initial);
    let changed = a.edit(&[
        "replace",
        saved_id,
        "manual",
        RULE,
        "--kind",
        "rule",
        "--file",
        "checks.rs",
    ]);
    assert_eq!(changed["status"], "pending");
    assert_eq!(review(), json!([]));
    fs::write(a.project.join("checks.rs"), "").unwrap();
    assert_eq!(review(), initial);
    assert_eq!(a.edit(&["suggest"]), json!([]));
}

#[test]
fn suggestions_leave_a_quiet_archive_untouched_and_honor_live_wal_commits() {
    let a = Archive::empty();
    let ts = Utc::now().timestamp() - DAY;
    a.prompts("one", &[(Some(ts), RULE)]);
    a.prompts("two", &[(Some(ts + 1), RULE)]);
    a.cli(&["build", "--quiet"]);
    let db = a.memory_file().with_file_name("engram.db");
    let journals = || ["db-wal", "db-shm", "db-journal"].map(|ext| db.with_extension(ext).exists());
    let before = journals();
    for args in [vec!["suggest"], vec!["suggest", "--rules"]] {
        assert_eq!(suggestion(&a.edit(&args), RULE)["session_count"], 2);
        assert_eq!(journals(), before);
    }
    for command in [
        ["memory", "list"].as_slice(),
        &["recall", "--intent", "memory"],
        &["lint", "--json"],
    ] {
        a.cli(command);
        assert_eq!(journals(), before, "{command:?}");
    }
    // A forced query must not ignore a build marker committed only in the WAL.
    let writer = rusqlite::Connection::open(&db).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode=WAL;
        INSERT OR REPLACE INTO meta (key, value) VALUES ('build_in_progress', '1');",
        )
        .unwrap();
    assert!(fs::metadata(db.with_extension("db-wal")).unwrap().len() > 0);
    let result = a.run(&["memory", "suggest", "--rules", "--force-gate"]);
    assert_eq!(result.status.code(), Some(6));
    let blocked: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(blocked["status"], "corrupt");
    assert_eq!(blocked["suggestions"], json!([]));
    let lint = a.run(&["lint", "--json"]);
    assert_eq!(lint.status.code(), Some(6));
    let report: Value = serde_json::from_slice(&lint.stdout).unwrap();
    assert!(report["issues"].to_string().contains("build_in_progress"));
}

#[test]
fn rule_review_never_refreshes_a_dormant_archive_with_new_sources() {
    let mut a = Archive::empty();
    a.cfg.gate.min_sessions = 3;
    a.cfg.save(Some(&a.dir.path().join("config.json"))).unwrap();
    let ts = Utc::now().timestamp() - DAY;
    a.prompts("first", &[(Some(ts), RULE)]);
    a.prompts("second", &[(Some(ts + 1), RULE)]);
    a.cli(&["build", "--quiet"]);
    a.prompts("third", &[(Some(ts + 2), RULE)]);
    let blocked = a.run(&["memory", "suggest", "--rules"]);
    assert_eq!(blocked.status.code(), Some(3));
    let gate: Value = serde_json::from_slice(&blocked.stdout).unwrap();
    assert_eq!(gate["status"], "dormant");
    assert_eq!(gate["suggestions"], json!([]));
    let forced = a.edit(&["suggest", "--rules", "--force-gate"]);
    assert_eq!(suggestion(&forced, RULE)["session_count"], 2);
    assert!(!a.project.join("AGENTS.md").exists());
    assert!(!a.memory_file().exists());
}

#[test]
fn relative_directories_do_not_match_same_suffix_in_a_different_root() {
    let a = Archive::new();
    fs::create_dir_all(a.project.join("links/library")).unwrap();
    let relative = ["suggest", "--cwd", "links/library"];
    assert_eq!(a.edit(&relative), json!([]));
    let combined = a.edit(&["suggest", "--cwd", "both"]);
    assert_eq!(combined.as_array().unwrap().len(), 3, "{combined}");
    let fields = [
        "add",
        "nested",
        "OnlyInsideReader",
        "--kind",
        "rule",
        "--cwd",
    ];
    a.reject(&[&fields[..], &["both"]].concat());
    a.edit(&[&fields[..], &["links/library"]].concat());
    assert_eq!(
        a.edit(&["list", "--cwd", "./links/library"])[0]["text"],
        "OnlyInsideReader"
    );
    assert_eq!(a.edit(&["list", "--cwd", "other"]), json!([]));
}

#[test]
fn conflicts_revocations_and_forgotten_selections_do_not_become_active_history() {
    let a = Archive::new();
    let first = a.edit(&[
        "add",
        "matching",
        "FirstChoice",
        "--kind",
        "rule",
        "--cwd",
        "reader",
    ]);
    let id = first["id"].as_str().unwrap();
    let rival = a.edit(&["add", "matching", "SecondChoice", "--kind", "rule"]);
    assert_eq!(rival["status"], "conflict");
    assert!(a
        .edit(&["list"])
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["status"] == "conflict"));
    let conflict = a.recall("reader", None);
    assert!(
        !conflict.contains("FirstChoice") && !conflict.contains("SecondChoice"),
        "{conflict}"
    );
    assert!(!a
        .recall("reader", Some("FirstChoice"))
        .contains("FirstChoice"));
    assert_eq!(
        a.edit(&["confirm", id, "--cwd", "reader"])["status"],
        "active"
    );
    let approved = a.recall("reader", None);
    assert!(
        approved.contains("FirstChoice") && !approved.contains("SecondChoice"),
        "{approved}"
    );
    a.reject(&["revoke", id, "--cwd", "other"]);
    assert_eq!(
        a.edit(&["revoke", id, "--cwd", "reader"])["status"],
        "revoked"
    );
    assert!(!a.recall("reader", None).contains("FirstChoice"));
    let latest = a.edit(&[
        "replace",
        id,
        "matching",
        "FinalChoice",
        "--kind",
        "rule",
        "--cwd",
        "reader",
    ]);
    let new_id = latest["id"].as_str().unwrap();
    let text = a.recall("reader", None);
    assert!(
        text.contains("FinalChoice") && !text.contains("FirstChoice"),
        "{text}"
    );
    a.reject(&["forget", new_id]);
    a.reject(&["forget", new_id, "--apply", "--cwd", "other"]);
    a.edit(&["forget", new_id, "--apply", "--cwd", "reader"]);
    assert!(!fs::read_to_string(a.memory_file())
        .unwrap()
        .contains("FinalChoice"));
    let after = a.recall("reader", None);
    for choice in ["FirstChoice", "SecondChoice", "FinalChoice"] {
        assert!(!after.contains(choice), "{after}");
    }
}

#[test]
fn checks_are_live_and_inconclusive_records_never_leak_into_recall() {
    let a = Archive::new();
    let add = ["add", "guide", "GuideMarker", "--kind", "workflow"];
    a.reject(&[&add[..], &["--expires", "2026-02-30"]].concat());
    a.reject(&[&add[..], &["--file", "guide.md", "--commit", "deadbee"]].concat());
    a.reject(&[&add[..], &["--file", "../guide.md"]].concat());
    let guide = a.edit(&[&add[..], &["--file", "guide.md", "--expires", "2099-12-31"]].concat());
    assert_eq!(guide["status"], "pending");
    a.reject(&["confirm", guide["id"].as_str().unwrap()]);
    let empty = a.recall("reader", None);
    assert!(!empty.contains("GuideMarker"));
    fs::write(a.project.join("guide.md"), "test").unwrap();
    let file = a.project.join("Cargo.toml");
    fs::write(&file, "[package]\nversion = \"1.0.0\"\n").unwrap();
    let version = a.edit(&[
        "add",
        "release",
        "VersionMarker",
        "--kind",
        "background",
        "--version-is",
        "1.0.0",
    ]);
    assert_eq!(version["status"], "active");
    let commit = a.edit(&[
        "add",
        "history",
        "CommitMarker",
        "--kind",
        "pitfall",
        "--commit",
        "deadbee",
    ]);
    assert_eq!(commit["status"], "pending");
    let before = fs::read(a.memory_file()).unwrap();
    let live = a.recall("reader", None);
    assert!(
        live.contains("GuideMarker")
            && live.contains("VersionMarker")
            && !live.contains("CommitMarker"),
        "{live}"
    );
    fs::remove_file(a.project.join("guide.md")).unwrap();
    fs::write(&file, "[package]\nversion = \"2.0.0\"\n").unwrap();
    let later = a.recall("reader", None);
    assert!(
        !later.contains("GuideMarker") && !later.contains("VersionMarker"),
        "{later}"
    );
    assert!(a
        .edit(&["list"])
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["status"] == "pending"));
    assert_eq!(fs::read(a.memory_file()).unwrap(), before);
}

#[test]
fn decay_is_a_review_hint_and_never_supplies_an_expiry_or_overrides_a_condition() {
    let a = Archive::new();
    let default = a.edit(&["add", "reply", "UseChinese", "--kind", "preference"]);
    assert_eq!(default["decay_type"], "unknown");
    let add = |key, decay| {
        [
            "add",
            key,
            "ApiMarker",
            "--kind",
            "decision",
            "--decay-type",
            decay,
        ]
    };
    a.reject(&add("sdk", "automatic"));
    for name in ["reality", "decision", "relevance", "unknown"] {
        let saved = a.edit(&add(name, name));
        assert_eq!(saved["decay_type"], name);
        assert_eq!(saved["status"], "active");
        assert_eq!(saved.get("expires"), Some(&Value::Null));
    }
    let sdk = a.edit(&add("sdk", "dependency"));
    assert_eq!(sdk["decay_type"], "dependency");
    assert_eq!(sdk.get("expires"), Some(&Value::Null));
    assert!(a.edit(&["list"]).as_array().unwrap().contains(&sdk));
    let id = sdk["id"].as_str().unwrap();
    let before = fs::read(a.memory_file()).unwrap();
    let reviews = a.review_messages();
    assert!(
        reviews.contains(id) && !reviews.contains("ApiMarker"),
        "{reviews}"
    );
    assert!(!reviews.contains(default["id"].as_str().unwrap()));
    let recalled = a.recall("reader", Some("sdk"));
    assert!(
        recalled.contains("ApiMarker")
            && recalled.contains("复核")
            && recalled.contains("dependency"),
        "{recalled}"
    );
    assert_eq!(fs::read(a.memory_file()).unwrap(), before);

    let file = a.project.join("package.json");
    fs::write(&file, r#"{"version":"1.2.3"}"#).unwrap();
    let next = a.edit(&[
        "replace",
        id,
        "sdk",
        "PinnedMarker",
        "--kind",
        "decision",
        "--decay-type",
        "dependency",
        "--version-is",
        "1.2.3",
    ]);
    assert_eq!(next["decay_type"], "dependency");
    assert!(a.recall("reader", None).contains("PinnedMarker"));
    let guarded = a.review_messages();
    assert!(!guarded.contains(id) && !guarded.contains(next["id"].as_str().unwrap()));
    fs::write(file, r#"{"version":"1.2.4"}"#).unwrap();
    assert!(!a.recall("reader", None).contains("PinnedMarker"));
}

#[test]
fn enforced_user_notes_and_corrections_fold_in_handoffs_but_retain_evidence() {
    let a = Archive::empty();
    let ts = Utc::now().timestamp() - DAY;
    let correction = "纠正一下，IndexGate 改为手动更新。";
    let other = "纠正一下，IndexGate 改为自动更新。";
    a.prompts("one", &[(Some(ts), correction), (Some(ts + 1), RULE)]);
    a.prompts(
        "two",
        &[
            (Some(ts + 2), other),
            (Some(ts + 3), RULE),
            (Some(ts + 4), correction),
        ],
    );
    a.cli(&["build", "--quiet"]);
    let rules = a.edit(&["suggest", "--rules"]);
    let item = suggestion(&rules, RULE);
    let session = item["session_id"].as_str().unwrap();
    let at = item["reference"].as_str().unwrap();
    let saved = a.save_rule("KeepGateManual", session, at);
    let id = saved["id"].as_str().unwrap();
    let second = a.edit(&["add", "index", correction, "--kind", "pitfall"]);
    let id2 = second["id"].as_str().unwrap();
    let resume = || a.cli(&["recall", "--intent", "resume"]);
    let initial = resume();
    assert!(
        initial.contains(RULE)
            && initial.contains("KeepGateManual")
            && initial.contains(correction)
    );
    let file = a.project.join("checks.rs");
    fs::write(&file, "#[test] fn manual_only() {}").unwrap();
    let linked = a.edit(&[
        "enforce",
        id,
        "--kind",
        "test",
        "--target",
        "checks.rs",
        "--symbol",
        "manual_only",
    ]);
    for key in ["id", "key", "text", "source", "created_at", "status"] {
        assert_eq!(linked[key], saved[key], "{key}");
    }
    assert_eq!(linked["disposition"], "enforced");
    assert_eq!(linked["enforcement"]["kind"], "test");
    assert_eq!(linked["enforcement"]["target"], "checks.rs");
    assert_eq!(linked["enforcement"]["symbol"], "manual_only");
    assert_eq!(linked["enforcement"]["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(linked["enforcement_state"], "unchanged");
    a.edit(&["enforce", id2, "--kind", "code", "--target", "checks.rs"]);
    let before = fs::read(a.memory_file()).unwrap();
    let listed = a.edit(&["list"]);
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert!(listed.as_array().unwrap().contains(&linked));
    let folded = a.recall("reader", None);
    assert!(
        folded.contains("已落实")
            && !folded.contains("KeepGateManual")
            && !folded.contains(correction)
    );
    let rpc = a.rpc(json!({"intent":"resume", "cwd":"reader"})).unwrap();
    assert_eq!(rpc["isError"], false);
    let brief = handle_rpc_checked(
        &a.cfg,
        a.cfg.kb_root.as_ref(),
        "tools/call",
        &json!({"name":"engram_context", "arguments":{"cwd":"reader", "brief":true}}),
    )
    .unwrap();
    assert_eq!(brief["isError"], false);
    for text in [
        resume(),
        a.cli(&["recall", "--intent", "resume", "--max-tokens", "300"]),
        a.cli(&["context", "--brief", "--json"]),
        rpc["content"][0]["text"].as_str().unwrap().to_owned(),
        brief["content"][0]["text"].as_str().unwrap().to_owned(),
    ] {
        assert!(text.contains(other), "{text}");
        for hidden in ["KeepGateManual", "DeltaGate", "改为手动更新"] {
            assert!(!text.contains(hidden), "{hidden} in {text}");
        }
    }
    assert_eq!(a.edit(&["suggest", "--rules"]), json!([]));
    assert!(a.cli(&["show", session, "--at", at]).contains(RULE));
    assert!(a.cli(&["decisions", "IndexGate"]).contains(correction));
    assert_eq!(fs::read(a.memory_file()).unwrap(), before);
    fs::remove_file(file).unwrap();
    assert_eq!(a.edit(&["suggest", "--rules"]), rules);
    assert!(resume().contains("KeepGateManual"));
    a.cli(&["workspace", "bind", session, "--cwd", "other"]);
    assert!(!a.recall("reader", None).contains("KeepGateManual"));
    assert_eq!(fs::read(a.memory_file()).unwrap(), before);
}

#[test]
fn changed_missing_and_unavailable_targets_restore_prose_until_explicitly_relinked() {
    let a = Archive::new();
    let saved = a.edit(&["add", "gate", "GateMarker", "--kind", "rule"]);
    let id = saved["id"].as_str().unwrap();
    let file = a.project.join("ci.yml");
    let link = ["enforce", id, "--kind", "ci", "--target", "ci.yml"];
    a.reject(&link);
    fs::write(&file, "name: Guard\n").unwrap();
    let linked = a.edit(&link);
    assert!(!a.review_messages().contains(id));
    let before = fs::read(a.memory_file()).unwrap();
    let check = |state| {
        let listed = a.edit(&["list"]);
        assert_eq!(listed[0]["status"], "active");
        assert_eq!(listed[0]["enforcement_state"], state);
        let recalled = a.recall("reader", None);
        assert!(
            recalled.contains("复核") && recalled.contains("GateMarker"),
            "{recalled}"
        );
        let reviews = a.review_messages();
        assert!(
            reviews.contains(id) && !reviews.contains("GateMarker"),
            "{reviews}"
        );
        assert_eq!(fs::read(a.memory_file()).unwrap(), before);
    };
    fs::remove_file(&file).unwrap();
    check("missing");
    fs::create_dir(&file).unwrap();
    check("unavailable");
    fs::remove_dir(&file).unwrap();
    fs::write(&file, "name: Guard\n# ChangedOutsideSymbol\n").unwrap();
    check("changed");
    a.edit(&["confirm", id]);
    assert_eq!(a.edit(&["list"])[0]["enforcement_state"], "changed");
    let updated = a.edit(&link);
    assert_ne!(
        linked["enforcement"]["sha256"],
        updated["enforcement"]["sha256"]
    );
    assert!(!a.recall("reader", None).contains("GateMarker"));
    assert!(!fs::read_to_string(a.memory_file())
        .unwrap()
        .contains("ChangedOutsideSymbol"));
    assert_eq!(a.edit(&["unenforce", id])["id"], id);
    assert!(a.recall("reader", None).contains("GateMarker"));
    a.edit(&link);
    let forgotten = a.edit(&["forget", id, "--apply"]);
    assert!(!forgotten.to_string().contains("ci.yml"));
    assert!(!fs::read_to_string(a.memory_file())
        .unwrap()
        .contains("ci.yml"));
}

#[test]
fn enforcement_cannot_bypass_scope_conflicts_expiry_or_local_conditions() {
    let a = Archive::new();
    let file = a.project.join("lint.toml");
    fs::write(&file, "checks = true").unwrap();
    let pref = a.edit(&["add", "lang", "Language", "--kind", "preference"]);
    let link = |id| ["enforce", id, "--kind", "lint", "--target", "lint.toml"];
    a.reject(&link(pref["id"].as_str().unwrap()));
    let saved = a.edit(&[
        "add",
        "gate",
        "HiddenMarker",
        "--kind",
        "rule",
        "--file",
        "active",
    ]);
    let id = saved["id"].as_str().unwrap();
    let active = a.project.join("active");
    a.reject(&link(id));
    fs::write(&active, "ok").unwrap();
    a.reject(&[&link(id)[..], &["--symbol", "missing"]].concat());
    a.reject(&[&link(id)[..], &["--cwd", "other"]].concat());
    a.edit(&link(id));
    fs::write(&file, "checks = false").unwrap();
    let hidden = |status| {
        let records = a.edit(&["list"]);
        let record = records
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap();
        assert_eq!(record["status"], status);
        assert!(!a.recall("reader", None).contains("HiddenMarker"));
        a.reject(&link(id));
    };
    fs::remove_file(&active).unwrap();
    hidden("pending");
    fs::write(&active, "ok").unwrap();
    assert!(a.recall("reader", None).contains("HiddenMarker"));
    a.edit(&["add", "gate", "OtherMarker", "--kind", "rule"]);
    hidden("conflict");
    a.edit(&["confirm", id]);
    a.edit(&["revoke", id]);
    hidden("revoked");
    a.edit(&["confirm", id]);
    let mut store: Value = serde_json::from_slice(&fs::read(a.memory_file()).unwrap()).unwrap();
    let items = store["entries"].as_array_mut().unwrap();
    let entry = items.iter_mut().find(|entry| entry["id"] == id).unwrap();
    entry["expires"] = json!(Local::now().date_naive().pred_opt());
    fs::write(a.memory_file(), store.to_string()).unwrap();
    hidden("expired");
    let review = a.review_messages();
    assert!(review.contains("已过期") && review.contains(id) && !review.contains("HiddenMarker"));
}

#[test]
fn enforcement_applies_to_the_effective_subproject_and_only_the_matching_sentence() {
    let a = Archive::empty();
    let ts = Utc::now().timestamp() - DAY;
    let next = "请检查 RiverTask 的进展。";
    let message = format!("{RULE}\n{next}");
    for (i, session) in ["one", "two", "sub1", "sub2"].iter().enumerate() {
        a.prompts(session, &[(Some(ts + i as i64), &message)]);
    }
    a.cli(&["build", "--quiet"]);
    let sub = a.project.join("nested");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("gate.rs"), "fn checked() {}").unwrap();
    let cwd = sub.to_str().unwrap();
    for id in ["codex:sub1", "codex:sub2"] {
        a.cli(&["workspace", "bind", id, "--cwd", cwd]);
    }
    let saved = a.edit(&["add", "gate", RULE, "--kind", "rule", "--cwd", cwd]);
    a.edit(&[
        "enforce",
        saved["id"].as_str().unwrap(),
        "--kind",
        "code",
        "--target",
        "gate.rs",
        "--cwd",
        cwd,
    ]);
    let brief: Value =
        serde_json::from_str(&a.cli(&["context", "--brief", "--cwd", cwd, "--json"])).unwrap();
    assert!(!brief.to_string().contains("DeltaGate"), "{brief}");
    let request = &brief["items"][0];
    assert_eq!(request["text"], next, "{brief}");
    let at = request["reference"].as_str().unwrap();
    assert!(
        at.contains(&format!("@ char {}~", RULE.chars().count() + 1)),
        "{at}"
    );
    assert!(a
        .cli(&["show", request["session_id"].as_str().unwrap(), "--at", at])
        .contains(next));
    assert!(a.cli(&["recall", "--intent", "resume"]).contains(RULE));
    let review = a.edit(&["suggest", "--rules"]);
    let item = suggestion(&review, RULE);
    assert_eq!(item["session_count"], 2, "{review}");
    assert!(item["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| !e["session_id"].as_str().unwrap().contains("sub")));
}
