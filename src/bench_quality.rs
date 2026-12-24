//! A fixed, independent corpus so changing --sessions affects only the timed benchmark.
use super::{writeln_stdout, BuildOptions, Config, SearchOptions, SourceConfig};
use anyhow::{bail, ensure, Result};
use engram::{builder, extract::est_tokens, recall};
use serde_json::json;
use std::{fs, path::Path};

const WORKSPACE: &str = "/bench/orchid";
const BUDGET: usize = 1200;
const CASES: &[(&str, &str, &str)] = &[
    ("监控 吞吐", "codex:metrics", "quartz sampler"),
    ("为什么监控吞吐下降？", "codex:metrics", "quartz sampler"),
    ("telemetry throughput", "codex:metrics", "quartz sampler"),
    ("docker release", "codex:rollout", "灰度批次"),
    ("TraceQueueWriter", "codex:writer", "single drain"),
    (
        "SQLITE_LOCKED_SHAREDCACHE",
        "codex:locked",
        "private handle",
    ),
    ("routemirror", "codex:route", "local inbox"),
];

fn seed(dir: &Path) -> Result<usize> {
    fs::create_dir_all(dir)?;
    let mut count = 0;
    let mut add = |id: &str, cwd: &str, prompt: &str, answer: &str| -> Result<()> {
        let ts = 1_765_000_000 + count * 60;
        let meta = json!({"type":"session_meta","timestamp":ts,
            "payload":{"session_id":id,"cwd":cwd}});
        let user = json!({"type":"response_item","timestamp":ts+1,
            "payload":{"type":"message","role":"user","content":prompt}});
        let reply = json!({"type":"response_item","timestamp":ts+2,
            "payload":{"type":"message","role":"assistant","phase":"final_answer","content":answer}});
        fs::write(
            dir.join(format!("rollout-{id}.jsonl")),
            format!("{meta}\n{user}\n{reply}\n"),
        )?;
        count += 1;
        Ok(())
    };
    // Only the answers contain the relevant evidence. Prompts with partial
    // matches are newer and receive the default title and freshness boosts.
    add(
        "metrics",
        WORKSPACE,
        "Explain the bottleneck",
        "Measure telemetry throughput with the quartz sampler.",
    )?;
    add(
        "rollout",
        WORKSPACE,
        "生产环境如何安排？",
        "容器发布按灰度批次执行。",
    )?;
    add(
        "writer",
        WORKSPACE,
        "Where do the traces go?",
        "TraceQueueWriter uses a single drain.",
    )?;
    add(
        "locked",
        WORKSPACE,
        "How was the contention handled?",
        "SQLITE_LOCKED_SHAREDCACHE requires a private handle.",
    )?;
    add(
        "route",
        "/bench/orchid/daemon",
        "Route the incoming notices",
        "routemirror forwards messages to the local inbox.",
    )?;
    for (i, topic) in ["图标", "布局", "配色", "文案", "目录", "手册"]
        .iter()
        .enumerate()
    {
        add(
            &format!("partial-{i}"),
            WORKSPACE,
            &format!("监控{topic}"),
            "材料已收齐。",
        )?;
    }
    add(
        "compose",
        WORKSPACE,
        "Docker compose",
        "Docker compose guide",
    )?;
    add(
        "split",
        WORKSPACE,
        "Trace queue writer",
        "trace queue writer example",
    )?;
    add(
        "similar",
        WORKSPACE,
        "SQLite locked sharedcache",
        "sqlite locked sharedcache case",
    )?;
    add(
        "other",
        "/training/bench/orchid",
        "routemirror",
        "routemirror saffronshadow demo",
    )?;
    add(
        "sibling",
        "/bench/orchid-sample",
        "routemirror",
        "routemirror tutorial",
    )?;
    add(
        "before",
        WORKSPACE,
        "离线快照保留期设为 90 天。",
        "已记录旧方案。",
    )?;
    add(
        "correction",
        WORKSPACE,
        "更正，离线快照保留期改为 14 天。",
        "收到。",
    )?;
    add(
        "echo",
        WORKSPACE,
        "复述原先的方案。",
        "原先离线快照保留期设为 90 天。",
    )?;
    let filler = "历史记录供交接时查阅。".repeat(360);
    add(
        "diagnosis",
        WORKSPACE,
        "排查离线快照。",
        &format!("SnapWriter 的历史。{filler}SnapWriter 的延迟来自串行解析。{filler}"),
    )?;
    Ok(count)
}

pub(super) fn run(base: &Path) -> Result<()> {
    let src = base.join("quality/transcripts");
    let kb = base.join("quality/kb");
    let count = seed(&src)?;
    let cfg = Config {
        sources: vec![SourceConfig {
            agent: "codex".into(),
            root: src.to_string_lossy().into_owned(),
        }],
        sources_only: true,
        kb_root: kb.to_string_lossy().into_owned(),
        ..Config::default()
    };
    let build = builder::run_build(
        &cfg,
        &kb,
        &BuildOptions {
            quiet: true,
            ..BuildOptions::default()
        },
    )?;
    ensure!(
        build.files_failed == 0 && build.sessions_total == count,
        "困难样本建库不完整"
    );
    let search = |query: &str| {
        recall::run_search(
            &cfg,
            &kb,
            &SearchOptions {
                query: query.into(),
                cwd: Some(WORKSPACE.into()),
                limit: 5,
                ..SearchOptions::default()
            },
        )
        .map(|(hits, _, _)| hits)
    };
    let mut first = 0;
    let mut reciprocal = 0.0;
    let mut evidence = 0;
    let mut handoff = 0;
    let mut isolated = true;
    let mut failures = Vec::new();
    for &(query, target, anchor) in CASES {
        let hits = search(query)?;
        isolated &= hits
            .iter()
            .all(|h| h.cwd == WORKSPACE || h.cwd == "/bench/orchid/daemon");
        let Some(pos) = hits.iter().position(|h| h.canonical_id == target) else {
            failures.push(format!("{query} 前五条缺少 {target}"));
            continue;
        };
        first += usize::from(pos == 0);
        reciprocal += 1.0 / (pos + 1) as f64;
        if pos != 0 {
            failures.push(format!("{query} 的 {target} 排在第 {} 位", pos + 1));
        }
        // The anchor is absent from the query, title and prompt. Test both
        // location and actual recovery in the user's small reading budget.
        let hit = &hits[pos];
        let timeline = recall::show_session_configured(
            &cfg,
            &kb,
            &hit.canonical_id,
            "timeline",
            Some(query),
            BUDGET,
        )?;
        let brief = recall::project_context(
            &cfg,
            &kb,
            &SearchOptions {
                query: query.into(),
                cwd: Some(WORKSPACE.into()),
                limit: 3,
                ..SearchOptions::default()
            },
            BUDGET,
        )?
        .render(BUDGET);
        if brief.contains(target) && brief.contains(anchor) && est_tokens(&brief) <= BUDGET {
            handoff += 1;
        } else {
            failures.push(format!("{query} 未在项目上下文中找回 {target} 的原文证据"));
        }
        if hit.match_location.is_some()
            && hit.snippet.contains(anchor)
            && timeline.is_some_and(|s| s.contains(anchor) && est_tokens(&s) <= BUDGET)
        {
            evidence += 1;
        } else {
            failures.push(format!("{query} 未定位到 {target} 的原文证据"));
        }
    }
    let n = CASES.len();
    let mrr = reciprocal / n as f64;
    // Completely absent and present only in a different workspace.
    let mut empty = 0;
    for query in ["northstarabsent", "saffronshadow"] {
        if search(query)?.is_empty() {
            empty += 1;
        } else {
            failures.push(format!("无答案查询 {query} 错误命中"));
        }
    }
    writeln_stdout(&format!(
        "会话级检索评测：Hit@1 {first}/{n} ｜ MRR@5 {mrr:.3} ｜ 时间线证据 {evidence}/{n} ｜ 接续证据 {handoff}/{n} ｜ 工作区隔离={isolated} ｜ 无答案 {empty}/2"
    ))?;
    // Historical quotes remain addressable. Only a question about a correction
    // should count the old value as a false positive.
    let mut quotes = 0;
    let mut rephrased = 0;
    let mut recovered = 0;
    let mut stale = 0;
    for (query, id, anchor, correction) in [
        (
            "我的原话：离线快照保留期设为 90 天",
            "before",
            "90 天",
            false,
        ),
        (
            "我的原话：离线快照保留期改为 14 天",
            "correction",
            "14 天",
            false,
        ),
        (
            "我后来把离线快照保留期改成了多少？",
            "correction",
            "14 天",
            true,
        ),
        (
            "离线快照保留期我后来怎么纠正的？",
            "correction",
            "14 天",
            true,
        ),
        ("SnapWriter 延迟", "diagnosis", "串行解析", false),
    ] {
        let hits = search(query)?;
        let Some(hit) = hits.first() else {
            failures.push(format!("{query} 无命中"));
            continue;
        };
        stale += usize::from(correction && hit.snippet.contains("90 天"));
        let speaker = if id == "diagnosis" {
            "assistant"
        } else {
            "prompt"
        };
        if hit.id != id || hit.match_field != speaker || !hit.snippet.contains(anchor) {
            failures.push(format!("{query} 首页首条缺少 {id} 的 {speaker} 证据"));
            continue;
        }
        quotes += usize::from(query.starts_with("我的原话"));
        rephrased += usize::from(correction);
        if let Some(reference) = &hit.reference {
            if let Some(text) = recall::show_at(&kb, &hit.canonical_id, &reference.parse()?, 240)? {
                if text.contains(anchor) && est_tokens(&text) <= 240 {
                    recovered += 1;
                    continue;
                }
            }
        }
        failures.push(format!("{query} 未能凭引用在 240 Token 内核对证据"));
    }
    writeln_stdout(&format!(
        "首条证据评测：原话 {quotes}/2 ｜ 改述 {rephrased}/2 ｜ 引用恢复 {recovered}/5 ｜ 修正问题旧值误召回 {stale}/2"
    ))?;
    if stale != 0 {
        failures.push("修正问题首条仍包含旧值".into());
    }
    if !isolated {
        failures.push("混入其他工作区结果".to_owned());
    }
    if !failures.is_empty() {
        bail!("会话级检索评测未通过：{}", failures.join("、"));
    }
    Ok(())
}
