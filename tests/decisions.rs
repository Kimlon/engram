use chrono::{Local, TimeZone};
use engram::builder::{run_build, BuildOptions};
use engram::config::{Config, GateConfig, SourceConfig};
use engram::extract::est_tokens;
use engram::mcp::{handle_rpc_checked, RpcError};
use engram::recall::DecisionKind;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

const TOPIC: &str = "AtlasLaunch";
const START: u64 = 1_796_083_200;

fn session(src: &Path, id: &str, cwd: &Path, offset: u64, turns: &[(&str, &str)]) {
    let start = START + offset;
    let mut lines = vec![json!({"type":"session_meta","timestamp":start,
        "payload":{"session_id":id,"cwd":cwd}})
    .to_string()];
    for (i, &(kind, text)) in turns.iter().enumerate() {
        let payload = if kind == "user" {
            json!({"type":"message","role":"user","content":text})
        } else {
            json!({"type":"message","role":"assistant","phase":kind,"content":text})
        };
        lines.push(
            json!({"type":"response_item","timestamp":start+i as u64+1,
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
    root: TempDir,
    cwd: PathBuf,
    cfg: Config,
}

impl Archive {
    fn build(active: bool) -> Self {
        let root = TempDir::new().unwrap();
        let src = root.path().join("sessions");
        let project = root.path().join("work/atlas");
        fs::create_dir(&src).unwrap();
        fs::create_dir_all(&project).unwrap();
        let cwd = project.canonicalize().unwrap();
        // Lexicographic ID order is deliberately opposite to the timeline.
        session(
            &src,
            "z-plan",
            &cwd,
            0,
            &[
                ("user", "请决定 AtlasLaunch 的启动默认值。"),
                (
                    "commentary",
                    "AtlasLaunch 临时方案 progress_only，测试通过。",
                ),
                ("final_answer", "最终决定，AtlasLaunch 默认开启。"),
            ],
        );
        session(
            &src,
            "m-fix",
            &cwd,
            100,
            &[
                ("user", "改一下，AtlasLaunch 默认关闭。"),
                ("final_answer", "已提交 479612d，更新 src/launch.rs。"),
                ("user", "改一下，LogStream 只记录错误。"),
                ("final_answer", "已提交 deadbee，LogStream 测试通过。"),
            ],
        );
        session(
            &src,
            "a-test",
            &cwd,
            200,
            &[
                ("user", "请验证 AtlasLaunch 启动行为，password=DemoValue88!"),
                ("final_answer", "AtlasLaunch 启动测试通过。"),
                ("user", "再核对 AtlasLaunch 的真机重启。"),
                (
                    "final_answer",
                    "AtlasLaunch 真机重启尚未验证，样本 DemoValue88! 需要清理。",
                ),
            ],
        );
        session(
            &src,
            "outside",
            &root.path().join("other/atlas"),
            300,
            &[
                ("user", "改一下，AtlasLaunch 改为 outside_only。"),
                ("final_answer", "已提交 badcafe，AtlasLaunch 真机验证通过。"),
            ],
        );
        let kb = root.path().join("kb");
        let cfg = Config {
            kb_root: kb.to_string_lossy().into_owned(),
            sources_only: true,
            sources: vec![SourceConfig {
                agent: "codex".into(),
                root: src.to_string_lossy().into_owned(),
            }],
            gate: GateConfig {
                min_sessions: if active { 1 } else { 100 },
                min_compression: 0.0,
                min_payoff: 0.0,
                ..GateConfig::default()
            },
            ..Config::default()
        };
        cfg.save(Some(&root.path().join("config.json"))).unwrap();
        let summary = run_build(&cfg, &kb, &BuildOptions::default()).unwrap();
        assert_eq!(summary.sessions_total, 4, "{:?}", summary.warnings);
        assert_eq!(
            summary.gate.status,
            if active { "active" } else { "dormant" }
        );
        Self { root, cwd, cfg }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_engram"))
            .current_dir(&self.cwd)
            .arg("--config")
            .arg(self.root.path().join("config.json"))
            .arg("decisions")
            .args(args)
            .output()
            .unwrap()
    }

    fn cli(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.cli(&[args, &["--json"]].concat())).unwrap()
    }

    fn mcp(&self, args: Value) -> Result<String, RpcError> {
        let reply = handle_rpc_checked(
            &self.cfg,
            Path::new(&self.cfg.kb_root),
            "tools/call",
            &json!({"name":"engram_decisions","arguments":args}),
        )?;
        assert_ne!(reply["isError"], true, "{reply}");
        Ok(reply["content"][0]["text"].as_str().unwrap().to_owned())
    }
}

#[test]
fn decisions_follow_the_original_turns_across_sessions_and_respect_project_and_topic() {
    let a = Archive::build(true);
    // No --cwd: the process is in work/atlas, not the other project named atlas.
    let report = a.json(&[TOPIC]);
    let events = report["events"].as_array().unwrap();
    let time = |event: &Value| event["origin"]["ts"].as_f64().unwrap();
    assert!(
        events.windows(2).all(|w| time(&w[0]) <= time(&w[1])),
        "{report}"
    );
    let text = a.cli(&[TOPIC, "--cwd", a.cwd.to_str().unwrap()]);
    let mcp = a.mcp(json!({"query":TOPIC,"cwd":a.cwd})).unwrap();
    assert_eq!(text.trim_end(), mcp.trim_end());
    let check =
        |kind: &str, session_id: &str, phrase: &str, role: &str, index: usize, offset: u64| {
            let event = events
                .iter()
                .find(|e| e["kind"] == kind && e["text"].as_str().unwrap().contains(phrase))
                .unwrap_or_else(|| panic!("missing {kind} {phrase}: {report}"));
            assert_eq!(event["session_id"], session_id);
            let origin = &event["origin"];
            assert_eq!(origin["role"], role);
            assert_eq!(origin["index"], index);
            let phase = if role == "prompt" {
                "unknown"
            } else {
                "final_answer"
            };
            assert_eq!(origin["phase"], phase);
            assert_eq!(time(event), (START + offset) as f64);
            let prefix = format!("{role} #{index} @ char ");
            assert!(
                event["location"]
                    .as_str()
                    .unwrap()
                    .strip_prefix(&prefix)
                    .is_some_and(|position| position.parse::<usize>().is_ok()),
                "{event}"
            );
            assert!(text.contains(session_id) && text.contains(phrase), "{text}");
        };
    check("decision", "codex:z-plan", "默认开启", "assistant", 1, 3);
    check("user_update", "codex:m-fix", "默认关闭", "prompt", 0, 101);
    check(
        "implementation",
        "codex:m-fix",
        "已提交 479612d",
        "assistant",
        0,
        102,
    );
    check(
        "verification",
        "codex:a-test",
        "启动测试通过",
        "assistant",
        0,
        202,
    );
    check(
        "pending",
        "codex:a-test",
        "真机重启尚未验证",
        "assistant",
        1,
        204,
    );
    for event in events.iter().filter(|e| e["kind"] == "verification") {
        assert!(
            !event["text"].as_str().unwrap().contains("尚未验证"),
            "{event}"
        );
    }
    let json = report.to_string();
    for excluded in [
        "codex:outside",
        "outside_only",
        "badcafe",
        "LogStream",
        "deadbee",
        "progress_only",
        "DemoValue88",
    ] {
        assert!(!json.contains(excluded), "{excluded}: {report}");
        assert!(!text.contains(excluded), "{excluded}: {text}");
    }
}

#[test]
fn empty_results_filters_and_text_budgets_are_consistent() {
    let a = Archive::build(true);
    for args in [
        &["qxzunmatched"][..],
        &[TOPIC, "--agent", "claude"],
        &[TOPIC, "--since", "2099-01-01"],
    ] {
        assert_eq!(a.json(args)["events"], json!([]), "{args:?}");
    }
    let cwd = a.cwd.to_str().unwrap();
    let cli = a.cli(&[
        TOPIC,
        "--cwd",
        cwd,
        "--agent",
        "codex",
        "--limit",
        "2",
        "--max-tokens",
        "120",
    ]);
    let mcp = a
        .mcp(json!({"query":TOPIC,"cwd":cwd,"agent":"codex","limit":2,"max_tokens":120}))
        .unwrap();
    assert_eq!(cli.trim_end(), mcp.trim_end());
    assert!(est_tokens(cli.trim_end()) <= 120, "{cli}");
    let page = a.json(&[TOPIC, "--limit", "1"]);
    let events = page["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(
        events
            .iter()
            .all(|e| e["session_id"] == events[0]["session_id"]),
        "{page}"
    );
}

#[test]
fn timeline_kind_is_explicit_and_has_the_same_cli_and_mcp_scope() {
    let a = Archive::build(true);
    let default = a.json(&[TOPIC]);
    assert!(default["page"].get("kind").is_none());
    assert!(default["page"].get("kinds").is_none());
    for (kind, label, phrase) in [
        ("pending", "待核实", "真机重启尚未验证"),
        ("user_update", "用户修正", "默认关闭"),
    ] {
        let args = [TOPIC, "--kind", kind];
        let report = a.json(&args);
        assert_eq!(report["page"]["kind"], kind);
        assert!(report["page"].get("kinds").is_none());
        assert!(report["page"].get("available_by_kind").is_none());
        let cli = a.cli(&args);
        let mcp = a
            .mcp(json!({"cwd":a.cwd,"query":TOPIC,"kind":kind,"status":false}))
            .unwrap();
        assert_eq!(cli.trim_end(), mcp.trim_end());
        assert!(cli.contains(label) && cli.contains(phrase), "{cli}");
        assert!(!cli.contains("启动测试通过") && !cli.contains("outside_only"));
    }

    let args = [TOPIC, "--kind", "verification", "--since", "2099-01-01"];
    let empty = a.json(&args);
    assert_eq!(empty["events"], json!([]));
    assert_eq!(empty["page"]["kind"], "verification");
    assert_eq!(empty["page"]["available_by_kind"], json!({}));
    let text = a
        .mcp(json!({"cwd":a.cwd,"query":TOPIC,"kind":"verification","since":"2099-01-01"}))
        .unwrap();
    assert_eq!(a.cli(&args).trim_end(), text.trim_end());
    assert!(text.contains("验证记录") && !text.contains("启动测试通过"));
    assert!(text.contains("未提取到相关证据"), "{text}");
}

#[test]
fn repeated_kind_flags_and_mcp_arrays_use_the_same_canonical_selection() {
    let a = Archive::build(true);
    let args = [TOPIC, "--kind", "pending", "--kind", "verification"];
    let report = a.json(&args);
    assert_eq!(report["page"]["kinds"], json!(["verification", "pending"]));
    assert_eq!(
        report["page"]["total_by_kind"],
        json!({"verification":1,"pending":1})
    );
    assert!(report["page"].get("kind").is_none());
    assert!(report["page"].get("available_by_kind").is_none());
    let text = a.cli(&args);
    assert!(text.contains("真机重启尚未验证") && text.contains("启动测试通过"));
    assert!(!text.contains("默认关闭"));
    let mcp = a.mcp(json!({"cwd":a.cwd,"query":TOPIC,"kinds":["verification","pending","verification"],"status":false})).unwrap();
    assert_eq!(text.trim_end(), mcp.trim_end());

    let duplicate = [TOPIC, "--kind", "pending", "--kind", "pending"];
    assert_eq!(a.json(&duplicate), a.json(&[TOPIC, "--kind", "pending"]));
    let mcp = a
        .mcp(json!({"cwd":a.cwd,"query":TOPIC,"kinds":["pending","pending"]}))
        .unwrap();
    assert_eq!(a.cli(&duplicate).trim_end(), mcp.trim_end());
}

#[test]
fn a_missing_kind_is_named_without_hiding_matches_or_widening_the_scope() {
    let a = Archive::build(true);
    let args = [TOPIC, "--kind", "artifact", "--kind", "verification"];
    let report = a.json(&args);
    assert_eq!(
        report["page"]["total_by_kind"],
        json!({"verification":1,"artifact":0})
    );
    assert!(report["page"].get("available_by_kind").is_none());
    assert_eq!(
        report["events"],
        a.json(&[TOPIC, "--kind", "verification"])["events"]
    );
    let text = a.cli(&args);
    let mcp = a
        .mcp(json!({"cwd":a.cwd,"query":TOPIC,"kinds":["verification","artifact","artifact"]}))
        .unwrap();
    assert_eq!(text.trim_end(), mcp.trim_end());
    assert!(text.contains("未提取到产物线索。"), "{text}");
    assert!(text.contains("启动测试通过") && !text.contains("真机重启尚未验证"));

    let all = a
        .mcp(json!({"cwd":a.cwd,"query":TOPIC,"kinds":DecisionKind::ALL}))
        .unwrap();
    assert!(all.contains("已选全部类型。"), "{all}");
    let missing = all
        .split_once("未提取到")
        .unwrap()
        .1
        .split('。')
        .next()
        .unwrap();
    assert!(missing.contains("产物线索") && !missing.contains("验证记录"));
}

#[test]
fn empty_kind_lists_only_counts_from_the_same_candidate_scope() {
    let a = Archive::build(true);
    let baseline = a.json(&[TOPIC, "--limit", "1"]);
    assert!(baseline["page"].get("available_by_kind").is_none());
    let events = baseline["events"].as_array().unwrap();
    assert!(!events.is_empty() && baseline["truncated"] == false);
    let mut counts = BTreeMap::<DecisionKind, usize>::new();
    for event in events {
        let kind = event["kind"].as_str().unwrap().parse().unwrap();
        *counts.entry(kind).or_default() += 1;
    }
    // Verification and pending are in a separate session from both other kinds.
    let missing = if counts.contains_key(&DecisionKind::Verification) {
        ["decision", "user_update"]
    } else {
        ["verification", "pending"]
    };
    for (key, value) in [("kind", json!(missing[0])), ("kinds", json!(missing))] {
        let mut args = vec![TOPIC, "--limit", "1", "--kind", missing[0]];
        if key == "kinds" {
            args.extend(["--kind", missing[1]]);
        }
        let empty = a.json(&args);
        assert_eq!(empty["events"], json!([]));
        assert_eq!(empty["page"][key], value);
        assert_eq!(empty["page"]["available_by_kind"], json!(counts));
        assert_eq!(empty["page"]["remaining_by_kind"], json!({}));
        let text = a.cli(&args);
        let mcp = a
            .mcp(json!({"cwd":a.cwd,"query":TOPIC,"limit":1,(key):value}))
            .unwrap();
        assert_eq!(text.trim_end(), mcp.trim_end());
        for (kind, n) in &counts {
            assert!(text.contains(&format!("{} {n}", kind.label())), "{text}");
        }
        for event in events {
            for key in ["reference", "text"] {
                assert!(!text.contains(event[key].as_str().unwrap()), "{text}");
            }
        }
    }
    let tiny = a.json(&[TOPIC, "--kind", "pending", "--max-tokens", "1"]);
    assert!(tiny["events"] == json!([]) && tiny["min_tokens"].is_number());
    assert!(tiny["page"].get("available_by_kind").is_none());
    assert!(a.json(&[TOPIC, "--status"])["page"]
        .get("available_by_kind")
        .is_none());
}

#[test]
fn overview_counts_only_the_requested_scope_and_keeps_the_evidence_private() {
    let a = Archive::build(true);
    let timeline = a.json(&[TOPIC]);
    assert!(timeline.get("overview").is_none());
    assert_eq!(
        a.mcp(json!({"cwd":a.cwd,"query":TOPIC,"overview":false}))
            .unwrap()
            .trim_end(),
        a.cli(&[TOPIC]).trim_end()
    );
    for scope in [&[][..], &["--limit", "1"], &["--since", "2099-01-01"]] {
        let full = a.json(&[&[TOPIC][..], scope].concat());
        assert_eq!(full["truncated"], false);
        let events = full["events"].as_array().unwrap();
        let args = [&[TOPIC, "--overview"][..], scope].concat();
        let report = a.json(&args);
        let overview = &report["overview"];
        assert_eq!(overview["total_evidence"], events.len());
        assert_eq!(overview["source_partial"], false);
        assert_eq!(report["events"], json!([]));
        assert_eq!(report["truncated"], false);
        for key in ["page", "items", "next_cursor", "min_tokens"] {
            assert!(report.get(key).is_none(), "{report}");
        }
        let counts = overview["total_by_kind"].as_object().unwrap();
        assert_eq!(counts.len(), 7);
        let text = a.cli(&args);
        assert!(text.contains("分类概览"), "{text}");
        let full_tokens = est_tokens(&text);
        assert_eq!(overview["full_tokens"], full_tokens);
        let budget = (full_tokens - 1).to_string();
        let short_args = [&args[..], &["--max-tokens", &budget]].concat();
        let short = a.json(&short_args);
        assert_eq!(short["overview"], *overview);
        assert_eq!(short["truncated"], false);
        assert!(short.get("min_tokens").is_none());
        let compact = a.cli(&short_args);
        assert!(
            compact.contains("分类概览") && compact.contains("现状未核实"),
            "{compact}"
        );
        assert!(
            compact.contains(&format!("共 {} 条", events.len())),
            "{compact}"
        );
        assert_eq!(compact.contains("--kind"), !events.is_empty(), "{compact}");
        for (name, total) in counts {
            let kind: DecisionKind = name.parse().unwrap();
            let n = events.iter().filter(|e| e["kind"] == name.as_str()).count();
            assert_eq!(*total, n, "{name}");
            assert!(
                compact.contains(&format!("{} {n}", kind.label())),
                "{compact}"
            );
            assert!(!compact.contains(&format!("--kind {name}")), "{compact}");
            if n > 0 {
                assert!(
                    text.contains(kind.label()) && text.contains(&format!("--kind {name}")),
                    "{text}"
                );
            }
        }
        let serialized = report.to_string();
        for event in timeline["events"].as_array().unwrap() {
            for key in ["text", "session_id", "reference"] {
                let hidden = event[key].as_str().unwrap();
                assert!(
                    !text.contains(hidden)
                        && !compact.contains(hidden)
                        && !serialized.contains(hidden)
                );
            }
        }
    }
    session(
        &a.root.path().join("sessions"),
        "new",
        &a.cwd,
        500,
        &[("user", "请检查 AtlasLaunch。")],
    );
    let report = a.json(&[TOPIC, "--overview"]);
    assert_eq!(report["has_unindexed_changes"], true);
    let full_tokens = report["overview"]["full_tokens"].as_u64().unwrap();
    let tiny = a.json(&[TOPIC, "--overview", "--max-tokens", "1"]);
    assert_eq!(report["overview"], tiny["overview"]);
    let min = tiny["min_tokens"].as_u64().unwrap();
    for budget in [min - 1, min, full_tokens] {
        let text = a.cli(&[TOPIC, "--overview", "--max-tokens", &budget.to_string()]);
        if budget >= min {
            assert!(text.contains("未索引变化"), "{text}");
        }
        let mcp = a
            .mcp(json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"max_tokens":budget}))
            .unwrap();
        assert_eq!(text.trim_end(), mcp.trim_end());
    }
}

#[test]
#[cfg(unix)]
fn before_rejects_a_local_midnight_skipped_by_a_time_zone_transition() {
    let zone = Path::new("/usr/share/zoneinfo/Pacific/Apia");
    if !zone.is_file() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_engram"))
        .env("TZ", zone)
        .arg("--kb")
        .arg(root.path())
        .args(["decisions", TOPIC, "--before", "2011-12-30"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("invalid local midnight"), "{stderr}");
}

fn archive_crossing_midnight() -> (Archive, u64) {
    let a = Archive::build(true);
    let midnight = Local
        .with_ymd_and_hms(2028, 5, 2, 0, 0, 0)
        .unwrap()
        .timestamp() as u64;
    let src = a.root.path().join("sessions");
    session(
        &src,
        "crossing",
        &a.cwd,
        midnight - START - 3,
        &[
            ("user", "请检查 CedarBridge 的预览。"),
            ("final_answer", "CedarBridge 预览验证通过。"),
            ("user", "改一下，CedarBridge 默认关闭。"),
            ("final_answer", "CedarBridge 发布尚未验证。"),
        ],
    );
    session(
        &src,
        "implicit",
        &a.cwd,
        midnight - START - 2,
        &[
            ("user", "请检查 OrbitDial 的预览。"),
            ("final_answer", "预览测试通过。"),
        ],
    );
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    (a, midnight)
}

#[test]
fn a_midnight_boundary_splits_one_session_without_relinking_an_earlier_prompt() {
    let (a, midnight) = archive_crossing_midnight();
    let early = a.json(&["CedarBridge", "--before", "2028-05-02"]);
    let later = a.json(&[
        "CedarBridge",
        "--since",
        "2028-05-02",
        "--before",
        "2028-05-03",
    ]);
    assert_eq!(early["events"].as_array().unwrap().len(), 2);
    assert_eq!(early["events"][1]["kind"], "verification");
    assert_eq!(
        early["events"][1]["origin"]["ts"].as_f64(),
        Some((midnight - 1) as f64)
    );
    assert_eq!(
        later["events"][0]["origin"]["ts"].as_f64(),
        Some(midnight as f64)
    );
    assert_eq!(later["events"][0]["kind"], "user_update");
    assert_eq!(later["events"][1]["kind"], "pending");
    let mut both = early["events"].as_array().unwrap().clone();
    both.extend_from_slice(later["events"].as_array().unwrap());
    assert_eq!(a.json(&["CedarBridge"])["events"], json!(both));
    let flags = [
        "OrbitDial",
        "--since",
        "2028-05-02",
        "--before",
        "2028-05-03",
    ];
    assert_eq!(a.json(&flags)["events"], json!([]));
    assert_eq!(a.json(&["OrbitDial"])["page"]["total_evidence"], 2);
}

#[test]
fn by_day_counts_messages_in_local_time_and_respects_the_requested_dates() {
    let (a, _) = archive_crossing_midnight();
    let args = ["CedarBridge", "--overview", "--by-day"];
    let report = a.json(&args);
    let overview = &report["overview"];
    assert_eq!(
        overview["by_day"],
        json!([
            {"date":"2028-05-02","count":2},
            {"date":"2028-05-01","count":2}
        ])
    );
    assert_eq!(overview["undated"], 0);
    assert_eq!(overview["total_evidence"], 4);
    assert_eq!(overview["source_partial"], false);
    let normal = a.json(&["CedarBridge", "--overview"]);
    assert_eq!(
        overview["total_by_kind"],
        normal["overview"]["total_by_kind"]
    );
    let day = [
        &args[..],
        &["--since", "2028-05-02", "--before", "2028-05-03"],
    ]
    .concat();
    let filtered = a.json(&day);
    assert_eq!(
        filtered["overview"]["by_day"],
        json!([{"date":"2028-05-02","count":2}])
    );
    assert_eq!(filtered["overview"]["total_evidence"], 2);
    assert_eq!(filtered["overview"]["total_by_kind"]["verification"], 0);
    let mcp = a.mcp(json!({"cwd":a.cwd,"query":"CedarBridge","overview":true,"by_day":true,"since":"2028-05-02","before":"2028-05-03"})).unwrap();
    assert_eq!(a.cli(&day).trim_end(), mcp.trim_end());
    let empty = a.json(&[&args[..], &["--before", "2028-05-01"]].concat());
    assert_eq!(empty["overview"]["by_day"], json!([]));
    assert_eq!(empty["overview"]["undated"], 0);
}

#[test]
fn by_day_keeps_dates_together_and_never_includes_session_details() {
    let (a, _) = archive_crossing_midnight();
    let args = ["CedarBridge", "--overview", "--by-day", "--max-tokens"];
    let tiny = a.json(&[&args[..], &["1"]].concat());
    let min = tiny["min_tokens"].as_u64().unwrap() as usize;
    let full = tiny["overview"]["full_tokens"].as_u64().unwrap() as usize;
    assert!(min > 1 && min < full);
    let timeline = a.json(&["CedarBridge"]);
    for budget in [min - 1, min, full - 1, full] {
        let tokens = budget.to_string();
        let flags = [&args[..], &[tokens.as_str()]].concat();
        let report = a.json(&flags);
        assert_eq!(report["overview"], tiny["overview"]);
        assert_eq!(report["events"], json!([]));
        assert_eq!(report["truncated"], budget < min);
        let text = a.cli(&flags);
        let mcp = a.mcp(json!({"cwd":a.cwd,"query":"CedarBridge","overview":true,"by_day":true,"max_tokens":budget})).unwrap();
        assert_eq!(text.trim_end(), mcp.trim_end());
        assert!(est_tokens(&text) <= budget);
        let serialized = report.to_string();
        for e in timeline["events"].as_array().unwrap() {
            for key in ["text", "reference", "session_id"] {
                let private = e[key].as_str().unwrap();
                assert!(!text.contains(private) && !serialized.contains(private));
            }
        }
        if budget < min {
            assert_eq!(report["min_tokens"], min);
            assert!(
                !text.contains("2028-05-") && text.contains(&min.to_string()),
                "{text}"
            );
            continue;
        }
        assert!(report.get("min_tokens").is_none());
        for expected in [
            "本地",
            "候选",
            "现状未核实",
            "变化",
            "2028-05-02  2 条",
            "2028-05-01  2 条",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        for flag in ["--since", "--before"] {
            assert_eq!(text.contains(flag), budget == full, "{text}");
        }
        assert_eq!(est_tokens(&text), if budget == full { full } else { min });
    }
}

#[test]
fn by_day_is_opt_in_and_false_preserves_the_requested_view() {
    let a = Archive::build(true);
    let report = a.json(&[TOPIC, "--overview"]);
    for key in ["by_day", "undated"] {
        assert!(report["overview"].get(key).is_none());
    }
    for overview in [false, true] {
        let default = a
            .mcp(json!({"cwd":a.cwd,"query":TOPIC,"overview":overview}))
            .unwrap();
        let explicit = a
            .mcp(json!({"cwd":a.cwd,"query":TOPIC,"overview":overview,"by_day":false}))
            .unwrap();
        assert_eq!(explicit, default);
    }
}

#[test]
fn later_mentions_in_crossing_sessions_cannot_exhaust_the_candidate_limit() {
    let a = Archive::build(true);
    let midnight = Local
        .with_ymd_and_hms(2028, 5, 2, 0, 0, 0)
        .unwrap()
        .timestamp() as u64;
    let src = a.root.path().join("sessions");
    session(
        &src,
        "earlier",
        &a.cwd,
        400,
        &[("user", "帮我看一下照明设备中的 HarborBeacon 指示灯。")],
    );
    for i in 0..26 {
        session(
            &src,
            &format!("newer-{i}"),
            &a.cwd,
            midnight - START - 2,
            &[
                ("user", "请检查其他设备。"),
                ("final_answer", "HarborBeacon 指示灯验证通过。"),
                ("user", "改一下，HarborBeacon 改成自动开启。"),
            ],
        );
    }
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    let flags = ["HarborBeacon", "--limit", "1", "--before", "2028-05-02"];
    let report = a.json(&flags);
    assert_eq!(report["events"][0]["session_id"], "codex:earlier");
    assert_eq!(report["page"]["total_evidence"], 1);
    let counts = a.json(&[&flags[..], &["--overview"]].concat());
    assert_eq!(counts["overview"]["total_by_kind"]["request"], 1);
    assert_eq!(counts["overview"]["total_evidence"], 1);
}

#[test]
fn local_day_scope_survives_the_minimum_overview_budget() {
    let a = Archive::build(true);
    let day = Local
        .timestamp_opt(START as i64 + 202, 0)
        .unwrap()
        .date_naive();
    let since = day.to_string();
    let before = day.succ_opt().unwrap().to_string();
    let notice = format!("本地 {since} 当天");
    let scope = [TOPIC, "--since", &since, "--before", &before];
    let timeline = a.json(&scope);
    let events = timeline["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert_eq!(timeline["since"], since);
    assert_eq!(timeline["before"], before);
    let text = a.cli(&scope);
    assert!(text.contains(&notice) && !text.contains(&before), "{text}");
    let mcp = a
        .mcp(json!({"cwd":a.cwd,"query":TOPIC,"since":since,"before":before}))
        .unwrap();
    assert_eq!(text.trim_end(), mcp.trim_end());

    // Include the unindexed-source warning in the actual minimum budget.
    session(
        &a.root.path().join("sessions"),
        "new",
        &a.cwd,
        500,
        &[("user", "请检查 AtlasLaunch。")],
    );
    let overview = [&scope[..], &["--overview", "--max-tokens"]].concat();
    let tiny = a.json(&[&overview[..], &["1"]].concat());
    let min = tiny["min_tokens"].as_u64().unwrap() as usize;
    let budget = min.to_string();
    let args = [&overview[..], &[budget.as_str()]].concat();
    let report = a.json(&args);
    assert!(min < report["overview"]["full_tokens"].as_u64().unwrap() as usize);
    assert_eq!(report["since"], since);
    assert_eq!(report["before"], before);
    assert_eq!(report["overview"], tiny["overview"]);
    assert_eq!(report["truncated"], false);
    assert_eq!(report["has_unindexed_changes"], true);
    let text = a.cli(&args);
    assert_eq!(est_tokens(&text), min);
    for hint in [notice.as_str(), "未索引变化", "现状未核实", "--kind"] {
        assert!(text.contains(hint), "{text}");
    }
    assert!(text.contains(&format!("共 {} 条", events.len())), "{text}");
    for kind in DecisionKind::ALL {
        let name = json!(kind);
        let count = events.iter().filter(|e| e["kind"] == name).count();
        assert!(
            text.contains(&format!("{} {count}", kind.label())),
            "{text}"
        );
    }
    let mcp = a.mcp(json!({"cwd":a.cwd,"query":TOPIC,"since":since,"before":before,"overview":true,"max_tokens":min})).unwrap();
    assert_eq!(text.trim_end(), mcp.trim_end());
}

#[test]
fn date_notices_distinguish_a_calendar_day_from_relative_and_longer_ranges() {
    let a = Archive::build(true);
    let before = "2099-01-01";
    for since in ["2098-12-31", "2098-12-30", "1D"] {
        let raw = format!(" {since} ");
        let args = [
            TOPIC, "--kind", "pending", "--since", &raw, "--before", before,
        ];
        let report = a.json(&args);
        assert_eq!(report["since"], since);
        assert_eq!(report["before"], before);
        let text = a.cli(&args);
        assert!(text.contains(since), "{text}");
        if since == "2098-12-31" {
            assert!(
                text.contains("本地 2098-12-31 当天") && !text.contains(before),
                "{text}"
            );
        } else {
            assert!(text.contains(&format!("{since}（含）")), "{text}");
            assert!(
                text.contains(&format!("{before}（不含）")) && !text.contains("当天"),
                "{text}"
            );
        }
        let mcp = a
            .mcp(json!({"cwd":a.cwd,"query":TOPIC,"kind":"pending","since":raw,"before":before}))
            .unwrap();
        assert_eq!(text.trim_end(), mcp.trim_end());
    }
    assert!(a.json(&[TOPIC, "--since", "  "]).get("since").is_none());
    let start = a.json(&[TOPIC, "--since", " 30d "]);
    assert_eq!(start["since"], "30d");
    assert!(start.get("before").is_none());
}

#[test]
fn before_scopes_the_timeline_selected_kinds_and_overview_consistently() {
    let a = Archive::build(true);
    let original = a.json(&[TOPIC]);
    assert!(original.get("before").is_none());
    session(
        &a.root.path().join("sessions"),
        "later",
        &a.cwd,
        90 * 86_400,
        &[
            ("user", "请验证 AtlasLaunch。"),
            ("final_answer", "AtlasLaunch 后续启动测试通过。"),
        ],
    );
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    assert!(a.cli(&[TOPIC]).contains("后续启动测试通过"));
    let since = "2026-01-01";
    let before = "2027-01-01";
    let check = |flags: &[&str], mut params: Value| {
        let args = [&[TOPIC, "--since", since, "--before", before][..], flags].concat();
        let report = a.json(&args);
        assert_eq!(report["before"], before);
        let text = a.cli(&args);
        assert!(
            text.contains(before) && !text.contains("后续启动测试通过"),
            "{text}"
        );
        params["cwd"] = json!(a.cwd);
        params["query"] = json!(TOPIC);
        params["since"] = json!(since);
        params["before"] = json!(before);
        assert_eq!(text.trim_end(), a.mcp(params).unwrap().trim_end());
        report
    };
    let timeline = check(&[], json!({}));
    assert_eq!(timeline["events"], original["events"]);
    let single = check(&["--kind", "verification"], json!({"kind":"verification"}));
    assert_eq!(single["page"]["total_evidence"], 1);
    let mixed = check(
        &["--kind", "verification", "--kind", "pending"],
        json!({"kinds":["pending","verification"]}),
    );
    assert_eq!(
        mixed["page"]["total_by_kind"],
        json!({"verification":1,"pending":1})
    );
    let overview = check(&["--overview"], json!({"overview":true}));
    assert_eq!(
        overview["overview"]["total_evidence"],
        timeline["page"]["total_evidence"]
    );
    assert_eq!(overview["overview"]["total_by_kind"]["verification"], 1);
    let budget = overview["overview"]["full_tokens"].as_u64().unwrap() - 1;
    let compact = check(
        &["--overview", "--max-tokens", &budget.to_string()],
        json!({"overview":true,"max_tokens":budget}),
    );
    assert_eq!(compact["overview"], overview["overview"]);
    assert_eq!(compact["truncated"], false);
    let empty = a.json(&[TOPIC, "--before", since, "--kind", "verification"]);
    assert_eq!(empty["before"], since);
    assert_eq!(empty["page"]["available_by_kind"], json!({}));
    assert!(a.cli(&[TOPIC, "--before", since]).contains(since));
}

#[test]
fn only_decisions_accepts_timeline_options_before_gate_wakeup() {
    let a = Archive::build(false);
    let kb = Path::new(&a.cfg.kb_root);
    let gate = kb.join("_system/gate.json");
    let before = fs::read(&gate).unwrap();
    fs::write(a.root.path().join("sessions/rollout-new.jsonl"), "{}\n").unwrap();

    let listed = handle_rpc_checked(&a.cfg, kb, "tools/list", &json!({})).unwrap();
    let tools = listed["tools"].as_array().unwrap();
    let schema = &tools
        .iter()
        .find(|t| t["name"] == "engram_decisions")
        .unwrap()["inputSchema"];
    let kind = &schema["properties"]["kind"];
    assert_eq!(kind["type"], "string");
    assert_eq!(schema["properties"]["before"]["type"], "string");
    for key in ["overview", "by_day"] {
        let flag = &schema["properties"][key];
        assert_eq!(flag["type"], "boolean");
        assert_eq!(flag["default"], false);
        assert!(!schema["required"].as_array().unwrap().contains(&json!(key)));
    }
    let multiple = &schema["properties"]["kinds"];
    assert_eq!(multiple["type"], "array");
    assert_eq!(multiple["minItems"], 1);
    assert_eq!(multiple["items"]["type"], "string");
    assert_eq!(multiple["items"]["enum"], kind["enum"]);
    for key in ["kind", "kinds", "before"] {
        assert!(schema["properties"][key].get("default").is_none());
        assert!(!schema["required"].as_array().unwrap().contains(&json!(key)));
    }
    let kinds = kind["enum"].as_array().unwrap();
    assert_eq!(kinds.len(), 7);
    for name in [
        "request",
        "decision",
        "user_update",
        "implementation",
        "verification",
        "pending",
        "artifact",
    ] {
        assert!(kinds.contains(&json!(name)), "{name}");
    }
    for tool in tools.iter().filter(|t| t["name"] != "engram_decisions") {
        for (key, value) in [
            ("kind", json!("pending")),
            ("kinds", json!(["pending"])),
            ("overview", json!(true)),
            ("by_day", json!(true)),
            ("before", json!("2027-01-01")),
        ] {
            assert!(tool["inputSchema"]["properties"].get(key).is_none());
            let params = json!({"name":tool["name"],"arguments":{(key):value}});
            let error = handle_rpc_checked(&a.cfg, kb, "tools/call", &params).unwrap_err();
            assert_eq!(error.code, -32602);
            assert!(error.message.contains(key), "{error:?}");
        }
    }
    let cursor = "p1-00000001-000000000000000000000000";
    for date in [
        "",
        " ",
        "30d",
        "2026-2-03",
        "2026-02-29",
        "2026-01-01T00:00:00Z",
        " 2026-01-01",
    ] {
        let out = a.run(&[TOPIC, "--before", date]);
        assert!(matches!(out.status.code(), Some(1 | 2)), "{date:?} {out:?}");
        let args = json!({"cwd":a.cwd,"query":TOPIC,"before":date});
        assert_eq!(a.mcp(args).unwrap_err().code, -32602, "{date:?}");
    }
    for since in ["2027-01-01", "2027-01-02"] {
        let out = a.run(&[
            TOPIC,
            "--overview",
            "--since",
            since,
            "--before",
            "2027-01-01",
        ]);
        assert!(matches!(out.status.code(), Some(1 | 2)), "{since} {out:?}");
        let args =
            json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"since":since,"before":"2027-01-01"});
        assert_eq!(a.mcp(args).unwrap_err().code, -32602, "{since}");
    }
    for args in [
        &[TOPIC, "--kind", "Pending"][..],
        &[TOPIC, "--kind", "user-update"],
        &[TOPIC, "--kind", "pending", "--kind", "unknown"],
        &[TOPIC, "--kind", "pending", "--status"],
        &[TOPIC, "--kind", "pending", "--kind", "decision", "--status"],
        &[TOPIC, "--overview", "--status"],
        &[TOPIC, "--overview", "--kind", "pending"],
        &[TOPIC, "--overview", "--cursor", cursor],
        &[TOPIC, "--by-day"],
        &[TOPIC, "--overview", "--by-day", "--status"],
        &[TOPIC, "--overview", "--by-day", "--kind", "pending"],
        &[TOPIC, "--overview", "--by-day", "--cursor", cursor],
        &[TOPIC, "--before", "2027-01-01", "--status"],
    ] {
        assert_eq!(a.run(args).status.code(), Some(2), "{args:?}");
    }
    for kind in [
        json!(null),
        json!(1),
        json!(["pending"]),
        json!(" "),
        json!("Pending"),
        json!("user-update"),
    ] {
        let args = json!({"cwd":a.cwd,"query":TOPIC,"kind":kind});
        assert_eq!(a.mcp(args).unwrap_err().code, -32602, "{kind}");
    }
    for kinds in [
        json!(null),
        json!("pending"),
        json!([]),
        json!([null]),
        json!(["pending", 1]),
        json!(["pending", " "]),
        json!(["Pending"]),
        json!(["unknown"]),
    ] {
        let args = json!({"cwd":a.cwd,"query":TOPIC,"kinds":kinds});
        assert_eq!(a.mcp(args).unwrap_err().code, -32602, "{kinds}");
    }
    for conflict in [
        json!({"cwd":a.cwd,"query":TOPIC,"kind":"pending","status":true}),
        json!({"cwd":a.cwd,"query":TOPIC,"kinds":["pending"],"status":true}),
        json!({"cwd":a.cwd,"query":TOPIC,"kind":"pending","kinds":["pending"]}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"status":true}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"kind":"pending"}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"kinds":["pending"]}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"cursor":cursor}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":null}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":"true"}),
        json!({"cwd":a.cwd,"query":TOPIC,"by_day":true}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":false,"by_day":true}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"by_day":null}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"by_day":"true"}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"by_day":true,"status":true}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"by_day":true,"kind":"pending"}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"by_day":true,"kinds":["pending"]}),
        json!({"cwd":a.cwd,"query":TOPIC,"overview":true,"by_day":true,"cursor":cursor}),
        json!({"cwd":a.cwd,"query":TOPIC,"before":"2027-01-01","status":true}),
        json!({"cwd":a.cwd,"query":TOPIC,"before":null}),
        json!({"cwd":a.cwd,"query":TOPIC,"before":20270101}),
    ] {
        assert_eq!(a.mcp(conflict).unwrap_err().code, -32602);
    }
    assert_eq!(fs::read(gate).unwrap(), before);
}

#[test]
fn invalid_parameters_and_dormant_gate_cannot_expose_decisions() {
    let a = Archive::build(false);
    for args in [
        json!({"cwd":a.cwd}),
        json!({"query":TOPIC}),
        json!({"cwd":a.cwd,"query":"  "}),
        json!({"cwd":"  ","query":TOPIC}),
        json!({"cwd":a.cwd,"query":TOPIC,"limit":0}),
        json!({"cwd":a.cwd,"query":TOPIC,"limit":13}),
        json!({"cwd":a.cwd,"query":TOPIC,"since":"bad-date"}),
    ] {
        assert_eq!(a.mcp(args.clone()).unwrap_err().code, -32602, "{args}");
    }
    let out = a.run(&[TOPIC, "--json"]);
    assert_eq!(out.status.code(), Some(3));
    let blocked: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(blocked["status"], "dormant");
    let denied = a.mcp(json!({"query":TOPIC,"cwd":a.cwd})).unwrap();
    assert!(
        denied.contains("[dormant]") && !denied.contains("479612d"),
        "{denied}"
    );
    let forced = a.cli(&[TOPIC, "--cwd", a.cwd.to_str().unwrap(), "--force-gate"]);
    assert!(forced.contains("479612d"), "{forced}");
    assert_eq!(
        forced.trim_end(),
        a.mcp(json!({"query":TOPIC,"cwd":a.cwd,"force_gate":true}))
            .unwrap()
            .trim_end()
    );
}

fn follow_up_report(topic: &str, turns: &[(&str, &str)]) -> Value {
    let a = Archive::build(true);
    let cwd = a.cwd.join("follow-up");
    let src = a.root.path().join("sessions");
    session(&src, "changes", &cwd, 400, turns);
    let summary = run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    assert_eq!(summary.files_failed, 0, "{:?}", summary.warnings);
    let report = a.json(&[topic, "--cwd", cwd.to_str().unwrap(), "--limit", "1"]);
    let events = report["events"].as_array().unwrap();
    // The limit applies to sessions, not to turns within the selected session.
    assert!(events.len() > 1, "{report}");
    assert!(
        events.iter().all(|e| e["session_id"] == "codex:changes"),
        "{report}"
    );
    report
}

#[test]
fn one_session_keeps_the_original_decision_and_both_reversals_in_order() {
    let report = follow_up_report(
        TOPIC,
        &[
            ("user", "请确定 AtlasLaunch 的默认开关。"),
            ("final_answer", "最终决定，AtlasLaunch 默认开启。"),
            ("user", "把 AtlasLaunch 改为默认关闭。"),
            ("user", "改回默认开启。"),
            ("user", "把 LogStream 改为仅记录错误。"),
            ("final_answer", "已提交 e7a8c15，更新日志级别。"),
        ],
    );
    let changes: Vec<_> = report["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "decision" || e["kind"] == "user_update")
        .collect();
    assert_eq!(changes.len(), 3, "{report}");
    for (event, (kind, role, index, phrase)) in changes.iter().zip([
        ("decision", "assistant", 0, "默认开启"),
        ("user_update", "prompt", 1, "改为默认关闭"),
        ("user_update", "prompt", 2, "改回默认开启"),
    ]) {
        assert_eq!(event["kind"], kind, "{event}");
        assert_eq!(event["origin"]["role"], role);
        assert_eq!(event["origin"]["index"], index);
        assert!(event["text"].as_str().unwrap().contains(phrase), "{event}");
    }
    let text = report.to_string();
    assert!(
        !text.contains("LogStream") && !text.contains("e7a8c15"),
        "{text}"
    );
}

#[test]
fn a_follow_up_can_share_the_subject_without_repeating_the_identifier() {
    let report = follow_up_report(
        "RiverPump",
        &[
            ("user", "请优化 RiverPump 的刷新。"),
            ("final_answer", "最终决定，刷新周期采用 500ms。"),
            ("user", "将这里的刷新周期改为 250ms。"),
            ("user", "把图标宽度改为 100。"),
            ("final_answer", "已提交 a0476eb，更新图标。"),
        ],
    );
    let events = report["events"].as_array().unwrap();
    assert!(
        events.iter().any(|e| {
            e["kind"] == "user_update"
                && e["origin"]["role"] == "prompt"
                && e["origin"]["index"] == 1
                && e["text"].as_str().unwrap().contains("刷新周期改为 250ms")
        }),
        "{report}"
    );
    let text = report.to_string();
    assert!(
        !text.contains("图标") && !text.contains("a0476eb"),
        "{text}"
    );
}

#[test]
fn missing_time_and_unordered_sources_are_distinct_and_excluded_by_time_filters() {
    let a = Archive::build(true);
    // Represent a client that only saved role arrays, plus one that recorded
    // the message order but only some timestamps. Session end dates are intact.
    let db =
        rusqlite::Connection::open(Path::new(&a.cfg.kb_root).join("_system/engram.db")).unwrap();
    db.execute_batch(r#"
        UPDATE source_records SET timeline_json='[]' WHERE canonical_id='codex:m-fix';
        UPDATE source_records SET timeline_json=json_set(timeline_json, '$[0].ts', 1, '$[2].ts', null)
            WHERE canonical_id='codex:a-test';
    "#).unwrap();
    drop(db);
    let report = a.json(&[TOPIC]);
    assert_eq!(report["uncertain_order"], true);
    let rows = report["events"].as_array().unwrap();
    let unknown = rows
        .iter()
        .filter(|e| e["session_id"] == "codex:m-fix")
        .collect::<Vec<_>>();
    assert_eq!(unknown.len(), 1, "{report}");
    assert_eq!(unknown[0]["ordered"], false);
    assert_eq!(unknown[0]["kind"], "user_update");
    assert!(unknown[0]["origin"]["ts"].is_null());
    // No chronology means we cannot attribute the commit to the prompt.
    assert!(!report.to_string().contains("479612d"));
    assert!(rows
        .iter()
        .any(|e| e["ordered"] == true && e["origin"]["ts"].is_null()));
    let text = a.cli(&[TOPIC]);
    assert!(text.contains("时间未知") && text.contains("时间和顺序未知"));
    let bounded = a.json(&[TOPIC, "--before", "2027-01-01"]);
    let known: Vec<_> = rows
        .iter()
        .filter(|e| e["origin"]["ts"].is_number())
        .collect();
    assert_eq!(bounded["events"], json!(known));
    let daily = [TOPIC, "--overview", "--by-day"];
    let counts = a.json(&daily);
    let undated = rows.len() - known.len();
    assert_eq!(counts["overview"]["undated"], undated);
    assert!(a.cli(&daily).contains(&format!("时间未知  {undated} 条")));
    let dates = counts["overview"]["by_day"].as_array().unwrap();
    let dated: u64 = dates.iter().map(|row| row["count"].as_u64().unwrap()).sum();
    assert_eq!(dated as usize, known.len());
    let filtered_days = a.json(&[&daily[..], &["--before", "2027-01-01"]].concat());
    assert_eq!(filtered_days["overview"]["undated"], 0);
    assert_eq!(filtered_days["overview"]["by_day"].as_array(), Some(dates));
    let filtered = a.json(&[TOPIC, "--since", "2026-01-01"]);
    let rows = filtered["events"].as_array().unwrap();
    assert!(rows
        .iter()
        .any(|e| e["session_id"] == "codex:a-test" && e["kind"] == "verification"));
    assert!(rows.iter().all(|e| e["origin"]["ts"]
        .as_f64()
        .is_some_and(|t| t >= START as f64)));
    assert_eq!(filtered["uncertain_order"], false);
}

#[test]
fn tied_times_are_not_a_claim_of_precedence_and_tiny_budgets_keep_valid_json() {
    let a = Archive::build(true);
    let db =
        rusqlite::Connection::open(Path::new(&a.cfg.kb_root).join("_system/engram.db")).unwrap();
    db.execute("UPDATE source_records SET timeline_json=json_set(timeline_json, '$[0].ts', ?1) WHERE canonical_id='codex:m-fix'",[START+3]).unwrap();
    let report = a.json(&[TOPIC]);
    assert_eq!(report["uncertain_order"], true);
    assert!(a.cli(&[TOPIC]).contains("无法判定先后"));
    let small = a.json(&[TOPIC, "--max-tokens", "1"]);
    assert_eq!(small["truncated"], true);
    assert_eq!(small["events"], json!([]));
}

#[test]
fn a_single_answer_can_report_a_commit_checks_and_a_remaining_gap() {
    let answer = "📌 FlashMap 已提交 c0ffeed，12 项测试通过，真机尚未验证。";
    let report = follow_up_report("FlashMap", &[
        ("user","我决定采用 FlashMap。"),
        ("final_answer",answer),
        ("user","FlashMap 是否改为默认开启？"),
        ("final_answer","> FlashMap 已提交 222aaaa。\n~~~\nFlashMap 测试通过。\n~~~\n建议 FlashMap 改为开启。"),
    ]);
    let events = report["events"].as_array().unwrap();
    assert_eq!(
        events
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "decision",
            "implementation",
            "verification",
            "pending",
            "request"
        ],
        "{report}"
    );
    for event in &events[1..4] {
        let at: usize = event["location"]
            .as_str()
            .unwrap()
            .split(" @ char ")
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let tail = answer.chars().skip(at).collect::<String>();
        assert!(tail.starts_with(event["text"].as_str().unwrap()), "{event}");
    }
    assert!(!events[2]["text"].as_str().unwrap().contains("尚未"));
}

#[test]
fn a_numeric_change_links_only_a_single_unambiguous_setting() {
    let a = Archive::build(true);
    let src = a.root.path().join("sessions");
    for (i, (topic, update)) in [
        ("MangoRefresh", "将这里的刷新周期改为 250ms。"),
        ("BayRefresh", "宽度改为 333。"),
        ("PineRefresh", "将刷新周期改为 444ms，超时改为 555ms。"),
        ("ElmRefresh", "改为 666ms？"),
    ]
    .iter()
    .enumerate()
    {
        let request = format!("请优化 {topic} 的刷新周期。");
        let answer = format!("最终决定，{topic} 的刷新周期采用 500ms。");
        session(
            &src,
            topic,
            &a.cwd,
            500 + 10 * i as u64,
            &[
                ("user", &request),
                ("final_answer", &answer),
                ("user", update),
            ],
        );
    }
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    let opts = engram::recall::SearchOptions {
        query: "MangoRefresh".into(),
        cwd: Some(a.cwd.display().to_string()),
        limit: 1,
        ..Default::default()
    };
    let kb = Path::new(&a.cfg.kb_root);
    let context = engram::recall::project_context(&a.cfg, kb, &opts, 90)
        .unwrap()
        .render(90);
    let brief = engram::recall::project_brief(&a.cfg, kb, &opts, 240)
        .unwrap()
        .render(240);
    assert!(
        context.contains("250ms") && brief.contains("250ms"),
        "{context} / {brief}"
    );
    for (topic, expected) in [
        ("MangoRefresh", true),
        ("BayRefresh", false),
        ("PineRefresh", false),
        ("ElmRefresh", false),
    ] {
        for suffix in ["改成了多少", "的刷新周期改成了多少", "的刷新周期改成了什么"]
        {
            let query = format!("我后来把 {topic} {suffix}？");
            let results = engram::recall::run_search(
                &a.cfg,
                kb,
                &engram::recall::SearchOptions {
                    query: query.clone(),
                    ..opts.clone()
                },
            )
            .unwrap()
            .0;
            let hit = &results[0];
            let origin = if expected {
                "prompt #1 @"
            } else {
                "prompt #0 @"
            };
            assert_eq!(hit.id, topic);
            assert!(
                hit.reference.as_deref().unwrap().starts_with(origin),
                "{query}: {}",
                hit.snippet
            );
            assert_eq!(hit.snippet.contains("250ms"), expected);
        }
    }
    for (topic, expected) in [
        ("MangoRefresh", "250ms"),
        ("BayRefresh", "500ms"),
        ("PineRefresh", "500ms"),
        ("ElmRefresh", "500ms"),
    ] {
        let data: Value = serde_json::from_slice(
            &Command::new(env!("CARGO_BIN_EXE_engram"))
                .arg("--config")
                .arg(a.root.path().join("config.json"))
                .arg("search")
                .arg(format!("{topic} 最后调整为多少"))
                .arg("--json")
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let hit = &data["hits"][0];
        assert!(
            hit["snippet"].as_str().unwrap().contains(expected),
            "{topic} {hit}"
        );
        if expected == "250ms" {
            assert!(hit["reference"]
                .as_str()
                .unwrap()
                .starts_with("prompt #1 @ char "));
        }
    }
}

#[test]
fn a_correction_in_the_same_message_does_not_inherit_a_different_tasks_checks() {
    let report = follow_up_report(
        "SandClock",
        &[
            ("user", "SandClock 的刷新周期是 500ms。改为 150ms。"),
            (
                "final_answer",
                "## SandClock\n已提交 1a2b3c4。\n## OtherTimer\n真机验证通过。已提交 eeeffff。",
            ),
        ],
    );
    let events = report["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "user_update" && e["text"] == "改为 150ms。"),
        "{report}"
    );
    assert!(events
        .iter()
        .any(|e| e["kind"] == "implementation" && e["text"].as_str().unwrap().contains("1a2b3c4")));
    assert!(!events.iter().any(|e| e["kind"] == "verification"));
    assert!(!report.to_string().contains("eeeffff"));
}

#[test]
fn long_status_sentences_keep_the_verifiable_clause_at_the_reported_offset() {
    let long = format!("SandClock 对接的{}", "待观察日志记录".repeat(75)) + "，真机尚未验证。";
    let report = follow_up_report(
        "SandClock",
        &[
            ("user", "请核实 SandClock 的实际状态。"),
            ("final_answer", &long),
        ],
    );
    let item = report["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "pending")
        .unwrap();
    let quote = item["text"].as_str().unwrap();
    assert!(quote.contains("尚未验证"));
    assert_eq!(item["clipped"], true);
    let pos = item["location"]
        .as_str()
        .unwrap()
        .split(" @ char ")
        .nth(1)
        .unwrap()
        .parse::<usize>()
        .unwrap();
    assert!(long
        .chars()
        .skip(pos)
        .collect::<String>()
        .starts_with(quote));
}

#[test]
fn correction_chain_keeps_the_last_revision_and_stops_at_a_new_task() {
    let report = follow_up_report(
        "MangoRefresh 的刷新周期",
        &[
            ("user", "请优化 MangoRefresh 的刷新周期。"),
            (
                "final_answer",
                "最终决定，MangoRefresh 的刷新周期采用 500ms。",
            ),
            ("user", "将这里的刷新周期改为 250ms。"),
            ("final_answer", "已经改成 250ms。"),
            ("user", "不对，改为 100ms。"),
            ("final_answer", "确认更新为 100ms。"),
            ("user", "请检查别的组件的图标宽度。"),
            ("user", "不对，改为 777。"),
        ],
    );
    let updates: Vec<_> = report["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "user_update")
        .map(|e| {
            (
                e["origin"]["index"].as_u64().unwrap(),
                e["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        updates,
        [
            (1, "将这里的刷新周期改为 250ms。"),
            (2, "不对，改为 100ms。")
        ],
        "{report}"
    );
}

#[test]
fn correction_chain_separates_sibling_fields_even_without_a_component_or_spaces() {
    let a = Archive::build(true);
    session(
        &a.root.path().join("sessions"),
        "siblings",
        &a.cwd,
        500,
        &[
            ("user", "请检查 TangoRead 的刷新周期和请求超时。"),
            ("final_answer", "刷新周期采用 500ms，请求超时为 5s。"),
            ("user", "将请求超时改为 8s。"),
            ("final_answer", "已更新。"),
        ],
    );
    let kb = Path::new(&a.cfg.kb_root);
    run_build(&a.cfg, kb, &BuildOptions::default()).unwrap();
    for (topic, expected) in [
        ("刷新周期", false),
        ("TangoRead刷新周期", false),
        ("TangoRead 的刷新周期", false),
        ("请求超时", true),
        ("TangoRead请求超时", true),
    ] {
        let opts = engram::recall::SearchOptions {
            query: topic.into(),
            cwd: Some(a.cwd.display().to_string()),
            limit: 1,
            ..Default::default()
        };
        let question = format!("我后来把{topic}改成了多少？");
        let recall = handle_rpc_checked(
            &a.cfg,
            kb,
            "tools/call",
            &json!({"name":"engram_recall","arguments":{"cwd":a.cwd,"query":question}}),
        )
        .unwrap();
        assert_ne!(recall["isError"], true, "{recall}");
        let history = a.mcp(json!({"query":topic,"cwd":a.cwd})).unwrap();
        let context = engram::recall::project_context(&a.cfg, kb, &opts, 180)
            .unwrap()
            .render(180);
        let brief = engram::recall::project_brief(&a.cfg, kb, &opts, 180)
            .unwrap()
            .render(180);
        for text in [
            recall["content"][0]["text"].as_str().unwrap(),
            &history,
            &context,
            &brief,
        ] {
            assert_eq!(text.contains("8s"), expected, "{topic}: {text}");
        }
    }
}

#[test]
fn correction_chain_requires_an_ordered_and_unambiguous_field() {
    let a = Archive::build(true);
    session(
        &a.root.path().join("sessions"),
        "fields",
        &a.cwd,
        500,
        &[
            ("user", "请检查 TangoRead 的刷新周期和请求超时。"),
            ("final_answer", "刷新周期采用 500ms，请求超时为 5s。"),
            ("user", "改为 77s。"),
            ("user", "将刷新周期改为 250ms。"),
            ("user", "将请求超时改为 8s。"),
            ("user", "不对，改为 9s。"),
            ("user", "将刷新周期改为 100ms。"),
        ],
    );
    let kb = Path::new(&a.cfg.kb_root);
    run_build(&a.cfg, kb, &BuildOptions::default()).unwrap();
    let all = a.cli(&["TangoRead"]);
    assert!(!all.contains("77s"), "{all}");
    let period = a.cli(&["TangoRead 的刷新周期"]);
    assert!(
        period.contains("250ms") && period.contains("100ms"),
        "{period}"
    );
    assert!(!period.contains("8s") && !period.contains("9s"), "{period}");
    let timeout = a.cli(&["TangoRead 的请求超时"]);
    assert!(
        timeout.contains("8s") && timeout.contains("9s"),
        "{timeout}"
    );
    assert!(
        !timeout.contains("250ms") && !timeout.contains("100ms"),
        "{timeout}"
    );
    let db = rusqlite::Connection::open(kb.join("_system/engram.db")).unwrap();
    db.execute(
        "UPDATE source_records SET timeline_json='[]' WHERE canonical_id='codex:fields'",
        [],
    )
    .unwrap();
    let unordered = a.cli(&["TangoRead"]);
    assert!(
        !unordered.contains("250ms") && !unordered.contains("9s"),
        "{unordered}"
    );
}

#[test]
fn correction_chain_guards_alternative_lists_and_identifier_fields() {
    let a = Archive::build(true);
    for (id, req, change) in [
        (
            "slash",
            "请检查 DeltaRead 的刷新周期/请求超时。",
            "改为 77s。",
        ),
        (
            "also",
            "请检查 OmegaRead 的刷新周期还有请求超时。",
            "改为 88s。",
        ),
        (
            "symbol",
            "请检查 ThetaRead 的 max_tokens 和请求超时。",
            "将请求超时改为 8s。",
        ),
        (
            "path",
            "请检查 /work/demo 下的 ZetaRead 的刷新周期。",
            "改为 250ms。",
        ),
    ] {
        session(
            &a.root.path().join("sessions"),
            id,
            &a.cwd,
            500,
            &[
                ("user", req),
                ("final_answer", "检查完毕。"),
                ("user", change),
            ],
        );
    }
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    for topic in [
        "DeltaRead 的刷新周期",
        "OmegaRead 的请求超时",
        "max_tokens",
        "ThetaRead max_tokens",
    ] {
        let text = a.cli(&[topic]);
        assert!(text.contains("请检查"), "{topic}: {text}");
        assert!(!text.contains("改为"), "{topic}: {text}");
    }
    assert!(a.cli(&["ThetaRead"]).contains("改为 8s"));
    assert!(a.cli(&["ZetaRead 的刷新周期"]).contains("改为 250ms"));
}

#[test]
fn ascii_slash_lists_do_not_assign_an_unnamed_change_to_either_field() {
    let a = Archive::build(true);
    let cases = [
        (
            "ThetaRead",
            "请检查 ThetaRead 的 timeout/retry。",
            "改为 77s。",
            "timeout",
            "retry",
        ),
        (
            "PiperRead",
            "Inspect PiperRead max_tokens / retry_count.",
            "Change it to 77s.",
            "max_tokens",
            "retry_count",
        ),
        (
            "MonoRead",
            "请检查 MonoRead 的 max-wait/retry-limit/pool_size。",
            "改为 77s。",
            "max-wait",
            "pool_size",
        ),
    ];
    for (component, request, change, _, _) in cases {
        session(
            &a.root.path().join("sessions"),
            component,
            &a.cwd,
            500,
            &[
                ("user", request),
                ("final_answer", "已检查。"),
                ("user", change),
            ],
        );
    }
    let kb = Path::new(&a.cfg.kb_root);
    run_build(&a.cfg, kb, &BuildOptions::default()).unwrap();
    for (component, _, _, first, second) in cases {
        let report = a.cli(&[component]);
        assert!(
            report.contains(component) && !report.contains("77s"),
            "{report}"
        );
        for field in [first, second] {
            let query = format!("{component} {field}");
            let opts = engram::recall::SearchOptions {
                query: query.clone(),
                cwd: Some(a.cwd.display().to_string()),
                limit: 1,
                ..Default::default()
            };
            let recall = handle_rpc_checked(&a.cfg,kb,"tools/call",
                &json!({"name":"engram_recall","arguments":{"cwd":a.cwd,"query":format!("我后来把{query}改成了多少？")}})).unwrap();
            assert_ne!(recall["isError"], true);
            for text in [
                a.mcp(json!({"cwd":a.cwd,"query":query})).unwrap(),
                recall["content"][0]["text"].as_str().unwrap().to_owned(),
                engram::recall::project_context(&a.cfg, kb, &opts, 240)
                    .unwrap()
                    .render(240),
                engram::recall::project_brief(&a.cfg, kb, &opts, 240)
                    .unwrap()
                    .render(240),
            ] {
                assert!(
                    text.contains(component) && !text.contains("77s"),
                    "{query}: {text}"
                );
            }
        }
    }
}

#[test]
fn ascii_slash_lists_keep_named_corrections_and_their_followups_separate() {
    let a = Archive::build(true);
    session(
        &a.root.path().join("sessions"),
        "fields",
        &a.cwd,
        500,
        &[
            ("user", "请检查 ThetaRead 的 timeout/retry。"),
            ("final_answer", "已检查。"),
            ("user", "将 timeout 改为 8s。"),
            ("user", "不对，改为 9s。"),
            ("user", "把 retry 改为 3。"),
        ],
    );
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    let all = a.cli(&["ThetaRead"]);
    assert!(
        all.contains("8s") && all.contains("9s") && all.contains("改为 3"),
        "{all}"
    );
    for field in ["ThetaRead 的 timeout", "timeout"] {
        let text = a.cli(&[field]);
        assert!(
            text.contains("8s") && text.contains("9s") && !text.contains("改为 3"),
            "{text}"
        );
    }
    for (field, value) in [("timeout", "9s"), ("retry", "改为 3")] {
        let reply = handle_rpc_checked(
            &a.cfg, Path::new(&a.cfg.kb_root), "tools/call",
            &json!({"name":"engram_recall","arguments":{"cwd":a.cwd,"query":format!("我后来把 ThetaRead 的 {field} 改成了多少？")}}),
        ).unwrap();
        assert_ne!(reply["isError"], true);
        let text = reply["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(value), "{field}: {text}");
    }
    let text = a.cli(&["ThetaRead retry"]);
    assert!(
        text.contains("改为 3") && !text.contains("8s") && !text.contains("9s"),
        "{text}"
    );
}

#[test]
fn ascii_slash_lists_ignore_paths_and_urls_in_single_setting_requests() {
    let a = Archive::build(true);
    let paths = [
        "/work/demo",
        "./config/key",
        "src/config",
        "src/config.toml",
        "https://host/settings",
        "C:/work/demo",
    ];
    for (i, path) in paths.iter().enumerate() {
        let name = format!("FileRead{i}");
        session(
            &a.root.path().join("sessions"),
            &name,
            &a.cwd,
            500,
            &[
                ("user", &format!("Inspect {name} timeout in {path}.")),
                ("user", "改为 27s。"),
            ],
        );
    }
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    for (i, path) in paths.iter().enumerate() {
        let text = a
            .mcp(json!({"cwd":a.cwd,"query":format!("FileRead{i}")}))
            .unwrap();
        assert!(
            text.contains(path) && text.contains("27s"),
            "{path}: {text}"
        );
    }
}

#[test]
fn single_ascii_fields_match_whole_identifiers_regardless_of_case() {
    let a = Archive::build(true);
    let src = a.root.path().join("sessions");
    for (component, field, change) in [
        ("ThetaRead", "readTimeout", "将 readTimeout 改为 8s。"),
        ("OtherRead", "MaxTokens", "改为 8s。"),
        ("GuardRead", "timeout_ms", "将 timeout_ms 改为 8s。"),
        ("LimitRead", "max-tokens", "改为 8s。"),
    ] {
        session(
            &src,
            component,
            &a.cwd,
            500,
            &[
                ("user", &format!("请检查 {component} 的 {field}。")),
                ("final_answer", "已检查。"),
                ("user", change),
                ("final_answer", "收到。"),
                ("user", "不对，改为 9s。"),
            ],
        );
    }
    session(
        &src,
        "WideRead",
        &a.cwd,
        500,
        &[
            ("user", "请检查 WideRead deadline_ms/retry_count。"),
            ("final_answer", "已检查。"),
            ("user", "将 deadline_ms 改为 8s。"),
            ("user", "不对，改为 9s。"),
        ],
    );
    run_build(&a.cfg, Path::new(&a.cfg.kb_root), &BuildOptions::default()).unwrap();
    for (query, applies) in [
        ("ThetaRead 的 readTimeout", true),
        ("ThetaRead 的 readTimeout?", true),
        ("ThetaRead 的 readTimeout？", true),
        ("OtherRead 的 MaxTokens", true),
        ("GuardRead", true),
        ("GuardRead timeout_ms", true),
        ("GuardRead 的 timeout", false),
        ("GuardRead timeout", false),
        ("timeout", false),
        ("LimitRead 的 max", false),
        ("LimitRead max", false),
        ("WideRead deadline", false),
        ("WideRead deadline_ms", true),
        ("WideRead", true),
    ] {
        let cli = a.cli(&[query]);
        let mcp = a.mcp(json!({"cwd": a.cwd, "query": query})).unwrap();
        assert_eq!(cli.trim_end(), mcp.trim_end());
        assert!(cli.contains("请检查"), "{query}: {cli}");
        for value in ["8s", "9s"] {
            assert_eq!(cli.contains(value), applies, "{query}: {cli}");
        }
    }
}
