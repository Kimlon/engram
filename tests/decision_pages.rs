use engram::config::Config;
use engram::extract::est_tokens;
use engram::mcp::handle_rpc_checked;
use engram::recall::DecisionKind;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const TOPIC: &str = "CedarLaunch";
const CWD: &str = "/work/cedar";
const PAGE: usize = 580;

fn run(dir: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_engram"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .args(["--config", "config.json"])
        .args(args)
        .output()
        .unwrap()
}

fn cli(dir: &TempDir, args: &[&str]) -> String {
    let out = run(dir, args);
    assert!(out.status.success(), "{args:?} {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn archive() -> TempDir {
    archive_with_suffix("")
}

fn archive_with_suffix(suffix: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("sessions");
    fs::create_dir(&src).unwrap();
    let config = json!({"kb_root":dir.path().join("kb"),"sources_only":true,
        "sources":[{"agent":"codex","root":src}],
        "gate":{"min_sessions":1,"min_compression":0,"min_payoff":0}});
    fs::write(dir.path().join("config.json"), config.to_string()).unwrap();
    // Only the oldest session has a correction and an unresolved check.
    // Each later session verifies the previous session's implementation.
    for i in 0..6 {
        let start = 1_796_083_200_u64 + i * 100;
        let id = format!("step-{i}");
        let meta = json!({"type":"session_meta","timestamp":start,
            "payload":{"session_id":id,"cwd":CWD}});
        let (prompt, check) = if i == 0 {
            (
                "改一下，CedarLaunch 自动启动默认关闭。".to_owned(),
                "CedarLaunch 真机重启尚未验证。".to_owned(),
            )
        } else {
            (
                format!("请复核 CedarLaunch 模块{i}配置。"),
                format!("CedarLaunch 模块{}缓存验证通过。", i - 1),
            )
        };
        let reply = format!("已实现 CedarLaunch 模块{i}缓存。最终决定，CedarLaunch 模块{i}路由采用串行队列。{check}{suffix}");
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

fn page(dir: &TempDir, status: bool, budget: usize, cursor: Option<&str>) -> Value {
    let extra: &[&str] = if status { &["--status"] } else { &[] };
    let report = query_page(dir, TOPIC, extra, budget, cursor);
    assert!(report["page"].get("kind").is_none());
    assert!(report["page"].get("kinds").is_none());
    assert!(report["page"].get("total_by_kind").is_none());
    report
}

fn query_page(
    dir: &TempDir,
    query: &str,
    extra: &[&str],
    budget: usize,
    cursor: Option<&str>,
) -> Value {
    let tokens = budget.to_string();
    let mut args = vec![
        "decisions",
        query,
        "--cwd",
        CWD,
        "--json",
        "--max-tokens",
        &tokens,
    ];
    args.extend_from_slice(extra);
    if let Some(token) = cursor {
        args.extend(["--cursor", token]);
    }
    serde_json::from_str(&cli(dir, &args)).unwrap()
}

fn reject_kind_cursor(dir: &TempDir, query: &str, cursor: &str, extra: &[&str]) {
    let mut args = vec!["decisions", query, "--cwd", CWD, "--cursor", cursor];
    args.extend_from_slice(extra);
    let out = run(dir, &args);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid or stale cursor"),
        "{out:?}"
    );
}

#[test]
fn every_kind_matches_the_same_events_in_the_full_timeline() {
    let dir = archive_with_suffix("CedarLaunch 入口在 src/launch.rs。");
    let all = page(&dir, false, 12_000, None);
    assert_eq!(all["truncated"], false);
    let kinds = [
        "request",
        "decision",
        "user_update",
        "implementation",
        "verification",
        "pending",
        "artifact",
    ];
    for kind in kinds {
        let expected: Vec<_> = all["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == kind)
            .collect();
        assert!(!expected.is_empty(), "{kind}");
        let report = query_page(&dir, TOPIC, &["--kind", kind], 12_000, None);
        assert_eq!(report["page"]["kind"], kind);
        assert!(report["page"].get("kinds").is_none());
        assert_eq!(report["events"], json!(expected), "{kind}");
        assert_eq!(report["truncated"], false);
        assert_page(&report, expected.len(), 0, None);
    }
    let flags: Vec<_> = kinds
        .into_iter()
        .rev()
        .flat_map(|kind| ["--kind", kind])
        .collect();
    let combined = query_page(&dir, TOPIC, &flags, 12_000, None);
    assert_eq!(combined["events"], all["events"]);
    assert_eq!(combined["page"]["kinds"], json!(kinds));
    assert!(combined["page"].get("kind").is_none());
}

#[test]
fn overview_keeps_all_seven_counts_across_both_budget_boundaries() {
    let dir = archive_with_suffix("CedarLaunch 入口在 src/launch.rs。");
    let all = page(&dir, false, 12_000, None);
    let counts = unread_kinds(&all, &BTreeSet::new());
    assert_eq!(counts.as_object().unwrap().len(), 7);
    let get = |budget| query_page(&dir, TOPIC, &["--overview"], budget, None);
    let tiny = get(1);
    let min = tiny["min_tokens"].as_u64().unwrap() as usize;
    let full_tokens = tiny["overview"]["full_tokens"].as_u64().unwrap() as usize;
    assert!(min > 1 && min < full_tokens);
    assert_eq!(tiny["overview"]["total_by_kind"], counts);
    assert_eq!(tiny["truncated"], true);
    assert!(tiny.get("next_cursor").is_none());
    for budget in [min - 1, min, full_tokens - 1, full_tokens] {
        let report = get(budget);
        assert_eq!(report["truncated"], budget < min);
        if budget < min {
            assert_eq!(report["min_tokens"], min);
        } else {
            assert!(report.get("min_tokens").is_none());
        }
        assert_eq!(report["overview"], tiny["overview"]);
        assert!(report.get("next_cursor").is_none());
    }
    let render = |budget: usize| {
        let text = cli(
            &dir,
            &[
                "decisions",
                TOPIC,
                "--cwd",
                CWD,
                "--overview",
                "--max-tokens",
                &budget.to_string(),
            ],
        );
        assert!(est_tokens(text.trim_end()) <= budget);
        text
    };
    let short = render(min - 1);
    assert!(
        !short.contains("--kind") && short.contains(&min.to_string()),
        "{short}"
    );
    let compact = render(min);
    assert_eq!(compact, render(full_tokens - 1));
    assert_eq!(est_tokens(&compact), min);
    assert!(compact.contains("--kind"), "{compact}");
    let full = render(full_tokens);
    assert_eq!(est_tokens(&full), full_tokens);
    for (name, n) in counts.as_object().unwrap() {
        let label = name.parse::<DecisionKind>().unwrap().label();
        assert!(!short.contains(label), "{short}");
        assert!(compact.contains(&format!("{label} {n}")), "{compact}");
        assert!(!compact.contains(&format!("--kind {name}")), "{compact}");
        assert!(full.contains(&format!("--kind {name}")), "{full}");
    }
}

#[test]
fn kind_counts_and_budgets_follow_the_filtered_cursor() {
    check_kind_pages(&["decision"]);
}

#[test]
fn combined_kinds_page_one_timeline_and_resume_after_reordering() {
    check_kind_pages(&["verification", "pending"]);
}

fn check_kind_pages(kinds: &[&str]) {
    let dir = archive();
    let timeline = page(&dir, false, 12_000, None);
    let expected: Vec<_> = timeline["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| kinds.contains(&e["kind"].as_str().unwrap()))
        .collect();
    let total = expected.len();
    assert!(total > 1);
    // Start in reverse order and resume in canonical order with a duplicate.
    let flag = |&kind| ["--kind", kind];
    let initial: Vec<_> = kinds.iter().rev().flat_map(flag).collect();
    let resumed: Vec<_> = kinds.iter().chain(&kinds[..1]).flat_map(flag).collect();
    let get = |budget, cursor: Option<&str>| {
        let flags = if cursor.is_some() { &resumed } else { &initial };
        let report = query_page(&dir, TOPIC, flags, budget, cursor);
        let stats = &report["page"];
        assert!(stats.get("available_by_kind").is_none());
        if let [kind] = kinds {
            assert_eq!(stats["kind"], *kind);
            assert!(stats.get("kinds").is_none());
            assert!(stats.get("total_by_kind").is_none());
        } else {
            assert!(stats.get("kind").is_none());
            assert_eq!(stats["kinds"], json!(kinds));
        }
        report
    };
    let tiny = get(1, None);
    assert_page(&tiny, total, total, None);
    let min = tiny["min_tokens"].as_u64().unwrap() as usize;
    let first = get(min, None);
    let cursor = first["next_cursor"].as_str().unwrap();
    let rest = first["page"]["next_page_tokens"].as_u64().unwrap() as usize;
    let budget = first["page"]["suggested_max_tokens"].as_u64().unwrap() as usize;
    assert!(min < budget && rest < budget);
    let all = get(budget, None);
    assert_eq!(all["events"], json!(expected));
    let counts = unread_kinds(&all, &BTreeSet::new());
    assert_eq!(counts.as_object().unwrap().len(), kinds.len());
    assert_eq!(tiny["page"]["remaining_by_kind"], counts);
    assert_page(&all, total, 0, None);
    assert_eq!(get(budget - 1, None)["truncated"], true);
    let seen = references(&first)
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    let unseen = unread_kinds(&all, &seen);
    let short = get(1, Some(cursor));
    for d in [&first, &short] {
        assert_page(d, total, total - seen.len(), None);
        assert_eq!(d["page"]["remaining_by_kind"], unseen);
    }
    assert_eq!(short["page"]["suggested_max_tokens"], rest);
    assert_eq!(get(rest - 1, Some(cursor))["truncated"], true);
    let tail = get(rest, Some(cursor));
    assert_page(&tail, total, 0, None);
    if kinds.len() > 1 {
        for report in [&tiny, &first, &short, &tail, &all] {
            assert_eq!(report["page"]["total_by_kind"], counts);
        }
        // At the minimum budget a matching kind may appear only on a later page.
        assert_eq!(first["events"].as_array().unwrap().len(), 1);
        let tokens = min.to_string();
        let mut args = vec!["decisions", TOPIC, "--cwd", CWD, "--max-tokens", &tokens];
        args.extend(initial);
        assert!(!cli(&dir, &args).contains("未提取到"));
    }
    assert_eq!(
        references(&tail).collect::<Vec<_>>(),
        references(&all)
            .filter(|at| !seen.contains(*at))
            .collect::<Vec<_>>()
    );
    reject_kind_cursor(&dir, TOPIC, cursor, &[]);
    reject_kind_cursor(&dir, TOPIC, cursor, &["--kind", "implementation"]);
}

#[test]
fn before_binds_the_cursor_even_if_no_events_were_excluded() {
    let dir = archive();
    let before = "2028-02-29";
    let flags = ["--before", before];
    let all = page(&dir, false, 12_000, None);
    let first = query_page(&dir, TOPIC, &flags, PAGE, None);
    let cursor = first["next_cursor"].as_str().unwrap();
    let rest = first["page"]["next_page_tokens"].as_u64().unwrap() as usize;
    let tail = query_page(&dir, TOPIC, &flags, rest, Some(cursor));
    assert_eq!(tail["before"], before);
    assert_eq!(tail["truncated"], false);
    assert_eq!(
        query_page(&dir, TOPIC, &flags, rest - 1, Some(cursor))["truncated"],
        true
    );
    let seen: BTreeSet<_> = references(&first).chain(references(&tail)).collect();
    assert_eq!(seen, references(&all).collect::<BTreeSet<_>>());
    assert_eq!(
        references(&first).count() + references(&tail).count(),
        seen.len()
    );
    reject_kind_cursor(&dir, TOPIC, cursor, &[]);
    reject_kind_cursor(&dir, TOPIC, cursor, &["--before", "2028-03-01"]);
    let plain = page(&dir, false, PAGE, None);
    reject_kind_cursor(&dir, TOPIC, plain["next_cursor"].as_str().unwrap(), &flags);
}

#[test]
fn cursor_is_bound_to_the_kind_even_when_every_event_matches() {
    let dir = archive_with_suffix("SpruceCheck 离线启动验证通过。");
    let query = "SpruceCheck";
    let flags = &["--kind", "verification"];
    let unfiltered = query_page(&dir, query, &[], 12_000, None);
    let filtered = query_page(&dir, query, flags, 12_000, None);
    assert_page(&filtered, 6, 0, None);
    assert_eq!(unfiltered["events"], filtered["events"]);
    let empty = query_page(&dir, query, &["--kind", "pending"], 12_000, None);
    assert_page(&empty, 0, 0, None);
    assert_eq!(empty["page"]["kind"], "pending");
    assert_eq!(empty["truncated"], false);
    let tiny = query_page(&dir, query, flags, 1, None);
    let budget = tiny["min_tokens"].as_u64().unwrap() as usize;
    let plain = query_page(&dir, query, &[], budget, None);
    let picked = query_page(&dir, query, flags, budget, None);
    assert_eq!(plain["events"], picked["events"]);
    let plain_cursor = plain["next_cursor"].as_str().unwrap();
    let picked_cursor = picked["next_cursor"].as_str().unwrap();
    assert_ne!(plain_cursor, picked_cursor);
    reject_kind_cursor(&dir, query, plain_cursor, flags);
    reject_kind_cursor(&dir, query, picked_cursor, &[]);

    // The pending filter contributes no events, but still binds the cursor.
    let both = &["--kind", "pending", "--kind", "verification"];
    let combined = query_page(&dir, query, both, 12_000, None);
    assert_eq!(combined["events"], filtered["events"]);
    assert_eq!(
        combined["page"]["kinds"],
        json!(["verification", "pending"])
    );
    assert!(combined["page"].get("kind").is_none());
    assert!(combined["page"].get("available_by_kind").is_none());
    reject_kind_cursor(&dir, query, picked_cursor, both);
    let first = query_page(&dir, query, both, 200, None);
    let cursor = first["next_cursor"].as_str().unwrap();
    let tail = query_page(&dir, query, both, 12_000, Some(cursor));
    for report in [&combined, &first, &tail] {
        assert_eq!(
            report["page"]["total_by_kind"],
            json!({"verification":6,"pending":0})
        );
        assert!(report["page"]["remaining_by_kind"].get("pending").is_none());
    }
    reject_kind_cursor(&dir, query, cursor, flags);
    reject_kind_cursor(
        &dir,
        query,
        cursor,
        &["--kind", "decision", "--kind", "verification"],
    );

    let none = query_page(
        &dir,
        query,
        &["--kind", "pending", "--kind", "request"],
        12_000,
        None,
    );
    assert_page(&none, 0, 0, None);
    assert_eq!(none["page"]["kinds"], json!(["request", "pending"]));
    assert_eq!(
        none["page"]["total_by_kind"],
        json!({"request":0,"pending":0})
    );
    assert_eq!(none["page"]["available_by_kind"], json!({"verification":6}));
}

fn references(report: &Value) -> impl Iterator<Item = &str> {
    report["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["reference"].as_str().unwrap())
}

fn assert_page(report: &Value, total: usize, remaining: usize, remaining_items: Option<usize>) {
    let stats = &report["page"];
    assert_eq!(stats["total_evidence"], total);
    assert_eq!(stats["shown_evidence"], references(report).count());
    assert_eq!(stats["remaining_evidence"], remaining);
    assert_eq!(stats["source_partial"], false);
    if remaining == 0 {
        assert!(stats.get("suggested_max_tokens").is_none());
        assert!(stats.get("next_page_tokens").is_none());
    }
    if let Some(items) = remaining_items {
        assert_eq!(stats["remaining_items"], items);
        assert!(stats.get("remaining_by_kind").is_none());
    } else {
        assert!(stats.get("remaining_items").is_none());
        let counts = stats["remaining_by_kind"].as_object().unwrap();
        let values = counts.values().map(|v| v.as_u64().unwrap());
        assert!(values.clone().all(|n| n > 0));
        assert_eq!(values.sum::<u64>(), remaining as u64);
    }
}

// The full report is chronological, while paging picks priority events first.
// Subtract the exact references already read, not a chronological prefix.
fn unread_kinds(all: &Value, seen: &BTreeSet<String>) -> Value {
    let mut counts = BTreeMap::new();
    for event in all["events"].as_array().unwrap() {
        if !seen.contains(event["reference"].as_str().unwrap()) {
            *counts
                .entry(event["kind"].as_str().unwrap())
                .or_insert(0usize) += 1;
        }
    }
    json!(counts)
}

fn chains(report: &Value) -> Vec<(&str, Vec<&str>)> {
    let events = report["events"].as_array().unwrap();
    report["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let refs = item["evidence"].as_array().unwrap();
            assert!(!refs.is_empty());
            let chain = refs
                .iter()
                .map(|i| {
                    let event = &events[i.as_u64().unwrap() as usize];
                    event["reference"].as_str().unwrap()
                })
                .collect();
            (item["status"].as_str().unwrap(), chain)
        })
        .collect()
}

fn check_tail_budget(
    dir: &TempDir,
    all: &Value,
    seen: &BTreeSet<String>,
    cursor: Option<&str>,
    budget: usize,
) {
    let status = all.get("items").is_some();
    let total = references(all).count();
    let tail = page(dir, status, budget, cursor);
    assert_eq!(tail["truncated"], false);
    assert!(tail.get("next_cursor").is_none());
    assert!(tail.get("min_tokens").is_none());
    assert_page(&tail, total, 0, status.then_some(0));
    let expected = references(all).filter(|at| !seen.contains(*at));
    assert_eq!(
        references(&tail).collect::<Vec<_>>(),
        expected.collect::<Vec<_>>()
    );
    if status {
        let expected = chains(all)
            .into_iter()
            .filter(|(_, refs)| !seen.contains(refs[0]))
            .collect::<Vec<_>>();
        assert_eq!(chains(&tail), expected);
    }

    let short = page(dir, status, budget - 1, cursor);
    assert_eq!(short["truncated"], true);
    assert!(references(&short).count() < total - seen.len());
    assert_eq!(short["page"]["suggested_max_tokens"], budget);
}

#[test]
fn pages_cover_the_full_report_without_repeating_or_splitting_evidence() {
    let dir = archive();
    for status in [false, true] {
        let all = page(&dir, status, 12_000, None);
        assert_eq!(all["truncated"], false);
        assert!(all.get("next_cursor").is_none());
        let expected = references(&all).collect::<BTreeSet<_>>();
        let full = if status { chains(&all) } else { Vec::new() };
        assert_page(&all, expected.len(), 0, status.then_some(0));
        if status {
            assert!(full.iter().any(|(_, chain)| chain.len() > 1));
        }
        let mut current = page(&dir, status, PAGE, None);
        assert!(current["next_cursor"].is_string(), "{current}");
        for kind in ["user_update", "pending"] {
            assert!(
                current["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|e| e["kind"] == kind),
                "{current}"
            );
        }
        let mut seen = BTreeSet::new();
        let mut remaining_items = full.len();
        let mut cursors = BTreeSet::new();
        let budget = current["page"]["suggested_max_tokens"].as_u64().unwrap() as usize;
        assert!(budget > PAGE);
        check_tail_budget(&dir, &all, &seen, None, budget);
        loop {
            let events = current["events"].as_array().unwrap();
            assert!(!events.is_empty(), "{current}");
            assert!(events
                .iter()
                .map(|e| e["origin"]["ts"].as_f64().unwrap())
                .is_sorted());
            for at in references(&current) {
                assert!(expected.contains(at) && seen.insert(at.to_owned()), "{at}");
            }
            if status {
                let items = chains(&current);
                remaining_items -= items.len();
                assert!(items.iter().all(|chain| full.contains(chain)), "{current}");
                assert_eq!(
                    items.iter().map(|(_, c)| c.len()).sum::<usize>(),
                    events.len()
                );
                let cited: BTreeSet<_> = items.into_iter().flat_map(|(_, chain)| chain).collect();
                assert_eq!(cited, references(&current).collect());
            } else {
                assert_eq!(
                    current["page"]["remaining_by_kind"],
                    unread_kinds(&all, &seen)
                );
            }
            assert_page(
                &current,
                expected.len(),
                expected.len() - seen.len(),
                status.then_some(remaining_items),
            );
            let Some(next) = current.get("next_cursor") else {
                assert_eq!(current["truncated"], false);
                break;
            };
            assert_eq!(current["truncated"], true);
            let token = next.as_str().unwrap();
            assert!(!token.is_empty() && cursors.insert(token.to_owned()));
            // A continuation starts where the next page's own retry would start.
            let budget = current["page"]["next_page_tokens"].as_u64().unwrap() as usize;
            check_tail_budget(&dir, &all, &seen, Some(token), budget);
            current = page(&dir, status, PAGE, Some(token));
            if budget > PAGE {
                assert_eq!(current["page"]["suggested_max_tokens"], budget);
            } else {
                assert_eq!(current["truncated"], false);
            }
        }
        assert!(cursors.len() >= 2, "expected a middle page");
        assert_eq!(remaining_items, 0);
        assert_eq!(
            seen.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            expected
        );
    }
}

#[test]
fn no_matches_leave_zero_evidence_in_both_views() {
    let dir = archive();
    for status in [false, true] {
        let mut args = vec!["decisions", "ZincWombat", "--cwd", CWD, "--json"];
        if status {
            args.push("--status");
        }
        let report: Value = serde_json::from_str(&cli(&dir, &args)).unwrap();
        assert!(references(&report).next().is_none());
        assert_page(&report, 0, 0, status.then_some(0));
        assert_eq!(report["truncated"], false);
        assert!(report.get("next_cursor").is_none());
        assert!(report.get("min_tokens").is_none());
    }
    let inbox: Value =
        serde_json::from_str(&cli(&dir, &["inbox", "--cwd", CWD, "--json"])).unwrap();
    assert!(inbox.get("page").is_none());
    assert!(inbox["coverage"].get("remaining_by_kind").is_none());
}

#[test]
fn first_page_keeps_the_earliest_and_latest_corrections_before_recent_details() {
    let dir = archive();
    for i in [3, 5] {
        let path = dir.path().join(format!("sessions/rollout-step-{i}.jsonl"));
        let input = fs::read_to_string(&path).unwrap();
        fs::write(path, input.replace("请复核 ", "改一下，")).unwrap();
    }
    cli(&dir, &["build", "--json"]);

    let first = page(&dir, false, PAGE, None);
    let events = first["events"].as_array().unwrap();
    let updates = events
        .iter()
        .filter(|e| e["kind"] == "user_update")
        .map(|e| e["session_id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(updates.first(), Some(&"codex:step-0"), "{updates:?}");
    assert_eq!(updates.last(), Some(&"codex:step-5"), "{updates:?}");
    for kind in [
        "pending",
        "decision",
        "request",
        "implementation",
        "verification",
    ] {
        assert!(events.iter().any(|e| e["kind"] == kind), "{kind}");
    }

    let token = first["next_cursor"].as_str().unwrap();
    let rest = page(&dir, false, 12_000, Some(token));
    let all = page(&dir, false, 12_000, None);
    let mut paged = references(&first)
        .chain(references(&rest))
        .collect::<Vec<_>>();
    let mut expected = references(&all).collect::<Vec<_>>();
    paged.sort_unstable();
    expected.sort_unstable();
    assert_eq!(paged, expected);
}

fn matching_text(
    dir: &TempDir,
    cfg: &Config,
    status: bool,
    budget: usize,
    cursor: Option<&str>,
) -> String {
    let tokens = budget.to_string();
    let mut args = vec!["decisions", TOPIC, "--cwd", CWD, "--max-tokens", &tokens];
    let mut params = json!({"query":TOPIC,"cwd":CWD,"max_tokens":budget});
    if status {
        args.push("--status");
        params["status"] = json!(true);
    }
    if let Some(token) = cursor {
        args.extend(["--cursor", token]);
        params["cursor"] = json!(token);
    }
    let text = cli(dir, &args);
    let rpc = handle_rpc_checked(
        cfg,
        &dir.path().join("kb"),
        "tools/call",
        &json!({"name":"engram_decisions","arguments":params}),
    )
    .unwrap();
    assert_eq!(
        text.trim_end(),
        rpc["content"][0]["text"].as_str().unwrap().trim_end()
    );
    assert!(est_tokens(text.trim_end()) <= budget);
    text
}

#[test]
fn short_budget_hint_preserves_the_minimum_page_and_its_cursor() {
    let dir = archive();
    let cfg = Config::load(Some(&dir.path().join("config.json"))).unwrap();
    for status in [false, true] {
        let tiny = page(&dir, status, 1, None);
        let min = tiny["min_tokens"].as_u64().unwrap() as usize;
        let first = page(&dir, status, min, None);
        let next = first["next_cursor"].as_str().unwrap();
        let needed = first["page"]["next_page_tokens"].as_u64().unwrap();
        let short = format!("续读 {needed} Token。");
        let budget = min + est_tokens(&short);
        let tight = page(&dir, status, budget, None);
        assert_eq!(tight["events"], first["events"]);
        assert_eq!(tight["page"], first["page"]);
        assert_eq!(tight["next_cursor"], next);

        let text = matching_text(&dir, &cfg, status, budget, None);
        assert!(
            text.contains(&short) || text.contains(&format!("--max-tokens {needed}")),
            "{text}"
        );
        assert!(text.contains(&format!("--cursor {next}")), "{text}");
        assert!(references(&first).all(|at| text.contains(at)), "{text}");
    }
}

#[test]
fn text_and_mcp_provide_the_same_cursor_and_a_larger_budget_can_resume_it() {
    let dir = archive();
    let cfg = Config::load(Some(&dir.path().join("config.json"))).unwrap();
    for status in [false, true] {
        check_resumption(&dir, &cfg, status);
    }
}

fn check_resumption(dir: &TempDir, cfg: &Config, status: bool) {
    let all = page(dir, status, 12_000, None);
    let total = references(&all).count();
    let first = page(dir, status, PAGE, None);
    let token = first["next_cursor"].as_str().unwrap();
    let mut seen = BTreeSet::new();
    let mut remaining_items = status.then(|| chains(&all).len());
    for cursor in [None, Some(token)] {
        let remaining = total - seen.len();
        let tiny = page(dir, status, 1, cursor);
        assert_eq!(tiny["truncated"], true);
        assert_eq!(tiny["events"], json!([]));
        assert_page(&tiny, total, remaining, remaining_items);
        if !status {
            assert_eq!(tiny["page"]["remaining_by_kind"], unread_kinds(&all, &seen));
        }
        let min = tiny["min_tokens"].as_u64().unwrap() as usize;
        assert!(min > 1);
        assert!(tiny.get("next_cursor").is_none() || tiny["next_cursor"].as_str() == cursor);
        assert!(tiny["page"].get("next_page_tokens").is_none());
        let suggested = tiny["page"]["suggested_max_tokens"].as_u64().unwrap() as usize;
        assert!(suggested > min);

        let retry = page(dir, status, min, cursor);
        let shown = references(&retry).count();
        assert!(shown > 0, "{retry}");
        assert_page(
            &retry,
            total,
            remaining - shown,
            remaining_items.map(|n| n - chains(&retry).len()),
        );

        let text = matching_text(dir, cfg, status, PAGE, cursor);
        let report = if cursor.is_some() {
            page(dir, status, PAGE, cursor)
        } else {
            first.clone()
        };
        assert_eq!(report["page"]["suggested_max_tokens"], suggested);
        assert!(references(&retry).all(|at| references(&report).any(|r| r == at)));
        seen.extend(references(&report).map(str::to_owned));
        let remaining = total - seen.len();
        remaining_items = remaining_items.map(|n| n - chains(&report).len());
        if let Some(next) = report.get("next_cursor") {
            assert!(text.contains(&format!("余 {remaining} 条")), "{text}");
            let budget = &report["page"]["next_page_tokens"];
            assert!(text.contains(&format!("--max-tokens {budget}")), "{text}");
            assert!(
                text.contains(&format!("--cursor {}", next.as_str().unwrap())),
                "{text}"
            );
        }
        assert!(references(&report).all(|at| text.contains(at)));
    }
    let rest = page(dir, status, 12_000, Some(token));
    assert!(rest.get("next_cursor").is_none());
    assert_page(&rest, total, 0, status.then_some(0));
    assert_eq!(
        references(&first).count() + references(&rest).count(),
        references(&all).count()
    );
    assert_eq!(
        references(&first)
            .chain(references(&rest))
            .collect::<BTreeSet<_>>(),
        references(&all).collect()
    );
}

#[test]
fn changed_scope_tampering_and_rebuilds_never_silently_restart_a_trace() {
    let dir = archive();
    let first = page(&dir, false, PAGE, None);
    let token = first["next_cursor"].as_str().unwrap();
    let reject = |query, cwd, cursor, extra: &[&str]| {
        let mut args = vec![
            "decisions",
            query,
            "--cwd",
            cwd,
            "--cursor",
            cursor,
            "--json",
        ];
        args.extend_from_slice(extra);
        let out = run(&dir, &args);
        assert!(!out.status.success(), "{args:?} {out:?}");
    };
    reject("OtherTopic", CWD, token, &[]);
    reject(TOPIC, "/work/cedar-next", token, &[]);
    reject(TOPIC, CWD, token, &["--limit", "5"]);
    reject(TOPIC, CWD, token, &["--status"]);
    let mut changed = token.to_owned();
    let last = changed.pop().unwrap();
    changed.push(if last == '0' { '1' } else { '0' });
    reject(TOPIC, CWD, &changed, &[]);
    let cfg = Config::load(Some(&dir.path().join("config.json"))).unwrap();
    if let Ok(reply) = handle_rpc_checked(
        &cfg,
        &dir.path().join("kb"),
        "tools/call",
        &json!({"name":"engram_decisions","arguments":{"query":TOPIC,"cwd":CWD,"cursor":changed}}),
    ) {
        assert_eq!(reply["isError"], true, "{reply}");
    }
    let path = dir.path().join("sessions/rollout-step-3.jsonl");
    let input = fs::read_to_string(&path).unwrap();
    fs::write(path, input.replace("串行队列", "全新的并行队列")).unwrap();
    cli(&dir, &["build", "--json"]);
    reject(TOPIC, CWD, token, &[]);
}
