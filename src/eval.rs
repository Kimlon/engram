//! Local retrieval evaluation. The report contains only opaque case labels,
//! diagnostics and counts. Never copy a private suite or its answers to the KB.
use super::{mcp, recall, writeln_stdout, Config, Database, GateCheck, KbReadLock, SearchOptions};
use anyhow::{bail, ensure, Context, Result};
use engram::bindings;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::{fs, path::Path, process::ExitCode, time::Instant};

pub(super) mod decisions;

const BUDGET: usize = 1200;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suite<T> {
    version: u32,
    cases: Vec<T>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    query: String,
    cwd: Option<String>,
    agent: Option<String>,
    #[serde(default)]
    expected: Vec<String>,
    #[serde(default)]
    no_answer: bool,
    evidence: Option<String>,
}

impl<T: serde::de::DeserializeOwned> Suite<T> {
    fn read(file: &Path) -> Result<Self> {
        let bytes = fs::read(file).context("无法读取评测题库")?;
        // A serde error can include the offending input, including credentials.
        let suite: Self = serde_json::from_slice(&bytes).map_err(|err| {
            anyhow::anyhow!("评测题库格式错误，行 {} 列 {}", err.line(), err.column())
        })?;
        ensure!(
            suite.version == 1 && !suite.cases.is_empty(),
            "需要 version 1 和非空 cases"
        );
        Ok(suite)
    }
}

fn validate_label<'a>(id: &'a str, labels: &mut HashSet<&'a str>, n: usize) -> Result<()> {
    ensure!(
        (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            && labels.insert(id),
        "第 {n} 题编号无效或重复"
    );
    Ok(())
}

fn full_id(id: &str) -> bool {
    id.split_once(':')
        .is_some_and(|(a, b)| !a.trim().is_empty() && !b.trim().is_empty() && id.trim() == id)
}

impl Suite<Case> {
    fn validate(&self) -> Result<()> {
        let mut labels = HashSet::new();
        for (ix, c) in self.cases.iter().enumerate() {
            let n = ix + 1;
            validate_label(&c.id, &mut labels, n)?;
            ensure!(
                !c.query.trim().is_empty()
                    && [&c.agent, &c.cwd, &c.evidence]
                        .into_iter()
                        .flatten()
                        .all(|v| !v.trim().is_empty()),
                "第 {n} 题的检索条件或证据为空"
            );
            ensure!(
                c.no_answer == c.expected.is_empty() && !(c.no_answer && c.evidence.is_some()),
                "第 {n} 题应指定目标会话或无答案，二者互斥"
            );
            ensure!(
                c.expected.iter().all(|id| full_id(id)),
                "第 {n} 题需要带客户端前缀的完整会话 ID"
            );
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct ResultRow<'a> {
    id: &'a str,
    rank: Option<usize>,
    outcome: &'static str,
    snippet: Option<bool>,
    timeline: Option<bool>,
    context: Option<bool>,
}

impl Case {
    // Check exact identities, including manual workspace overrides. Never let
    // a prefix resolve to another target or relax a scope to improve the score.
    fn diagnose(
        &self,
        cfg: &Config,
        db: &Database,
        manual: &HashMap<String, String>,
    ) -> Result<&'static str> {
        let mut lookup = db.conn.prepare_cached(
            "SELECT canonical_id, agent, cwd FROM sessions WHERE canonical_id IN (SELECT value FROM json_each(?1))")?;
        let mut rows = lookup.query([serde_json::to_string(&self.expected)?])?;
        let mut reason = "missing_target";
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let agent: String = row.get(1)?;
            let cwd: String = row.get(2)?;
            if self
                .agent
                .as_ref()
                .is_none_or(|a| agent.eq_ignore_ascii_case(a.trim()))
                && self.cwd.as_ref().is_none_or(|w| {
                    recall::workspace_matches(cfg, w, manual.get(&id).unwrap_or(&cwd))
                })
            {
                return Ok("not_top5");
            }
            reason = "out_of_scope";
        }
        Ok(reason)
    }

    fn score<'a>(
        &'a self,
        cfg: &Config,
        root: &Path,
        db: &Database,
        manual: &HashMap<String, String>,
    ) -> Result<ResultRow<'a>> {
        let opts = SearchOptions {
            query: self.query.clone(),
            cwd: self.cwd.clone(),
            agent: self.agent.clone(),
            limit: 5,
            ..Default::default()
        };
        let (hits, _, _) = recall::run_search(cfg, root, &opts)?;
        let targets: Vec<_> = hits
            .iter()
            .enumerate()
            .filter(|(_, h)| self.expected.contains(&h.canonical_id))
            .collect();
        let mut result = ResultRow {
            id: &self.id,
            rank: targets.first().map(|(i, _)| i + 1),
            outcome: "ok",
            snippet: None,
            timeline: None,
            context: None,
        };
        if self.no_answer {
            if !hits.is_empty() {
                result.outcome = "false_positive";
            }
        } else if targets.is_empty() {
            result.outcome = self.diagnose(cfg, db, manual)?;
        } else if let Some(anchor) = &self.evidence {
            let snippet = targets
                .iter()
                .any(|(_, h)| h.match_location.is_some() && h.snippet.contains(anchor));
            let mut timeline = false;
            for (_, h) in &targets {
                let text = recall::show_session_configured(
                    cfg,
                    root,
                    &h.canonical_id,
                    "timeline",
                    Some(&self.query),
                    BUDGET,
                )?;
                // Exclude the session heading and the turn marker, which are metadata.
                if text.is_some_and(|v| {
                    v.split("\n**[")
                        .skip(1)
                        .filter_map(|part| part.split_once("]**\n"))
                        .any(|(_, body)| body.trim_end().contains(anchor))
                }) {
                    timeline = true;
                    break;
                }
            }
            result.snippet = Some(snippet);
            result.timeline = Some(timeline);
            if self.cwd.is_some() {
                let brief = recall::project_context(
                    cfg,
                    root,
                    &SearchOptions { limit: 3, ..opts },
                    BUDGET,
                )?;
                result.context = Some(
                    targets
                        .iter()
                        .any(|(_, h)| brief.contains_evidence(&h.canonical_id, anchor)),
                );
            }
            if !snippet && !timeline {
                result.outcome = "evidence_miss";
            }
        }
        Ok(result)
    }
}

#[derive(Serialize)]
struct Latency {
    samples: usize,
    p50: f64,
    p95: f64,
}

fn measure(
    cfg: &Config,
    root: &Path,
    requests: &[serde_json::Value],
    rounds: u8,
) -> Result<Latency> {
    let mut micros = Vec::new();
    for pass in 0..=rounds {
        for (ix, args) in requests.iter().enumerate() {
            let t = Instant::now();
            let res = mcp::handle_rpc(cfg, root, "tools/call", args)?;
            let us = t.elapsed().as_micros();
            ensure!(res["isError"] != true, "第 {} 题 MCP 调用失败", ix + 1);
            if pass != 0 {
                micros.push(us);
            }
        }
    }
    micros.sort_unstable();
    let samples = micros.len();
    let percentile = |pct: usize| micros[(samples * pct).div_ceil(100) - 1] as f64 / 1000.0;
    Ok(Latency {
        samples,
        p50: percentile(50),
        p95: percentile(95),
    })
}

fn active_snapshot(root: &Path) -> Result<KbReadLock> {
    // Refuse dormant/incomplete snapshots before any MCP dispatch (which could
    // otherwise wake a dormant archive and change the corpus during a run).
    let guard = KbReadLock::acquire(root)?;
    match recall::check_gate(root, false) {
        GateCheck::Allowed => {}
        GateCheck::Dormant(_) => bail!("知识库休眠中，无法评测"),
        _ => bail!("知识库未就绪，请先检查 engram report"),
    }
    Ok(guard)
}

pub(super) fn run(
    cfg: &Config,
    root: &Path,
    file: &Path,
    rounds: u8,
    strict: bool,
    json: bool,
) -> Result<ExitCode> {
    let suite = Suite::read(file)?;
    suite.validate()?;
    let _guard = active_snapshot(root)?;
    let snapshot = recall::IndexSnapshot::read(cfg, root)?;
    let db = Database::open_readonly(root)?;
    let manual = bindings::list(root, false, None)?
        .into_iter()
        .filter(|r| r.bound)
        .map(|r| (r.session_id, r.cwd))
        .collect();
    let rows = suite
        .cases
        .iter()
        .map(|c| c.score(cfg, root, &db, &manual))
        .collect::<Result<Vec<_>>>()?;
    let requests:Vec<_> = suite.cases.iter().map(|c|json!({
        "name":"engram_search","arguments":{"query":c.query,"cwd":c.cwd,"agent":c.agent,"limit":5}
    })).collect();
    let latency = measure(cfg, root, &requests, rounds)?;
    let total = rows.len();
    let negatives = suite.cases.iter().filter(|c| c.no_answer).count();
    let positives = total - negatives;
    let hit_at_1 = rows.iter().filter(|r| r.rank == Some(1)).count();
    let hit_at_5 = rows.iter().filter(|r| r.rank.is_some()).count();
    let reciprocal = rows
        .iter()
        .filter_map(|r| r.rank)
        .map(|r| 1. / r as f64)
        .sum::<f64>();
    let mrr = reciprocal / positives.max(1) as f64;
    let passed = rows.iter().filter(|r| r.outcome == "ok").count();
    let false_positives = rows
        .iter()
        .filter(|r| r.outcome == "false_positive")
        .count();
    let evidence = suite.cases.iter().filter(|c| c.evidence.is_some()).count();
    let scoped = suite
        .cases
        .iter()
        .filter(|c| c.evidence.is_some() && c.cwd.is_some())
        .count();
    let snippet = rows.iter().filter(|r| r.snippet == Some(true)).count();
    let timeline = rows.iter().filter(|r| r.timeline == Some(true)).count();
    let recovered = rows
        .iter()
        .filter(|r| r.snippet == Some(true) || r.timeline == Some(true))
        .count();
    let context = rows.iter().filter(|r| r.context == Some(true)).count();
    if json {
        let report = json!({
            "version":1,"engram_version":env!("CARGO_PKG_VERSION"),"rounds":rounds,
            "checked_at":snapshot.checked_at,"has_unindexed_changes":snapshot.has_unindexed_changes,
            "summary":{"positives":positives,"negatives":negatives,"hit_at_1":hit_at_1,"hit_at_5":hit_at_5,
            "mrr_at_5":mrr,"false_positives":false_positives,"passed":passed,
            "evidence_cases":evidence,"snippet_hits":snippet,"timeline_hits":timeline,"evidence_hits":recovered,
            "context_cases":scoped,"context_hits":context,"mcp_search_ms":latency},
            "cases":rows
        });
        writeln_stdout(&serde_json::to_string_pretty(&report)?)?;
    } else {
        writeln_stdout(&format!("{}评测通过 {passed}/{total} ｜ Hit@1 {hit_at_1}/{positives} ｜ Hit@5 {hit_at_5}/{positives} ｜ MRR@5 {mrr:.3} ｜ 误命中 {false_positives}/{negatives}",snapshot.notice()))?;
        writeln_stdout(&format!("证据 {recovered}/{evidence} ｜ 片段 {snippet}/{evidence} ｜ 时间线 {timeline}/{evidence} ｜ 项目接续 {context}/{scoped}"))?;
        writeln_stdout(&format!(
            "MCP 检索（进程内，{} 次） p50 {:.2} ms ｜ p95 {:.2} ms",
            latency.samples, latency.p50, latency.p95
        ))?;
        for row in rows.iter().filter(|r| {
            r.outcome != "ok" || r.rank.is_some_and(|n| n > 1) || r.context == Some(false)
        }) {
            let rank = row.rank.map_or("-".into(), |n| n.to_string());
            let note = if row.context == Some(false) {
                " ｜ 接续缺少证据"
            } else {
                ""
            };
            writeln_stdout(&format!(
                "{} ｜ {} ｜ 排名 {rank}{note}",
                row.id, row.outcome
            ))?;
        }
    }
    Ok(if strict && passed != total {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
