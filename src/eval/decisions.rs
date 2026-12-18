//! Decision suites have their own evidence contracts. Only opaque IDs,
//! counts and fixed diagnostics may leave the local scoring pass.
use super::{active_snapshot, full_id, measure, validate_label, writeln_stdout, Suite};
use anyhow::{ensure, Result};
use engram::{
    config::Config,
    db::Database,
    model::Role,
    recall::{self, DecisionEvent, DecisionKind, DecisionReport, DecisionStatus, SearchOptions},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    process::ExitCode,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    query: String,
    cwd: String,
    agent: Option<String>,
    since: Option<String>,
    #[serde(default)]
    deep: bool,
    expected_status: Option<DecisionStatus>,
    limit: Option<usize>,
    max_tokens: Option<usize>,
    #[serde(default)]
    ordered: bool,
    #[serde(default)]
    no_answer: bool,
    #[serde(default)]
    required: Vec<Rule>,
    #[serde(default)]
    forbidden: Vec<Rule>,
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Rule {
    session_id: Option<String>,
    kind: Option<DecisionKind>,
    text: Option<String>,
    role: Option<Role>,
    index: Option<usize>,
}

impl Rule {
    fn valid(&self, required: bool) -> bool {
        if self.session_id.as_deref().is_some_and(|s| !full_id(s))
            || self.text.as_deref().is_some_and(|s| s.trim().is_empty())
        {
            return false;
        }
        if required {
            self.session_id.is_some() && self.kind.is_some() && self.text.is_some()
        } else {
            self.session_id.is_some()
                || self.kind.is_some()
                || self.text.is_some()
                || self.role.is_some()
                || self.index.is_some()
        }
    }
    fn matches(&self, event: &DecisionEvent) -> bool {
        self.kind.is_none_or(|k| k == event.kind) && self.matches_source(event)
    }

    fn matches_source(&self, event: &DecisionEvent) -> bool {
        self.role.is_none_or(|role| role == event.origin.role)
            && self.index.is_none_or(|i| i == event.origin.index)
            && self
                .session_id
                .as_ref()
                .is_none_or(|id| *id == event.session_id)
            && self.text.as_ref().is_none_or(|s| event.text.contains(s))
    }
}

#[derive(Serialize, Default)]
struct EvidenceCount {
    required: usize,
    matched: usize,
}

#[derive(Serialize)]
struct Row<'a> {
    id: &'a str,
    outcome: &'static str,
    required: usize,
    matched: usize,
    not_selected: usize,
    wrong_kind: usize,
    not_shown: usize,
    forbidden_hits: usize,
    pages: usize,
    references: usize,
    verified: usize,
    truncated: bool,
}

impl Case {
    fn validate(&self, n: usize) -> Result<()> {
        ensure!(
            !self.query.trim().is_empty()
                && !self.cwd.trim().is_empty()
                && self.agent.as_deref().is_none_or(|v| !v.trim().is_empty())
                && self.since.as_deref().is_none_or(|v| !v.trim().is_empty())
                && recall::parse_since_strict(self.since.as_deref()).is_ok()
                && self.limit.is_none_or(|l| (1..=12).contains(&l))
                && self.max_tokens.is_none_or(|b| (1..=6000).contains(&b)),
            "第 {n} 题的项目、查询或筛选参数无效"
        );
        ensure!(
            self.no_answer == self.required.is_empty()
                && !(self.no_answer && (self.ordered || self.expected_status.is_some()))
                && self.required.iter().all(|r| r.valid(true))
                && self.forbidden.iter().all(|r| r.valid(false)),
            "第 {n} 题的证据或无答案条件无效"
        );
        Ok(())
    }

    // Never let the stable tie-breaker between two session IDs prove chronology.
    fn in_order<'a>(&self, mut rest: impl Iterator<Item = &'a DecisionEvent>) -> bool {
        let mut previous: Option<&DecisionEvent> = None;
        for rule in &self.required {
            let Some(hit) = rest.find(|e| {
                e.ordered
                    && e.origin.ts.is_some()
                    && rule.matches(e)
                    && previous
                        .is_none_or(|p| p.session_id == e.session_id || p.origin.ts < e.origin.ts)
            }) else {
                return false;
            };
            previous = Some(hit);
        }
        true
    }

    // A global evidence match must not combine different items into a single claim.
    fn status_outcome(&self, report: &DecisionReport, expected: DecisionStatus) -> &'static str {
        let mut outcome = "status_mismatch";
        for item in report
            .items
            .iter()
            .flatten()
            .filter(|item| item.status == expected)
        {
            let events = item.evidence.iter().map(|&i| &report.events[i]);
            if !self
                .required
                .iter()
                .all(|rule| events.clone().any(|e| rule.matches(e)))
            {
                continue;
            }
            if !self.ordered || self.in_order(events) {
                return "ok";
            }
            outcome = "unconfirmed_order";
        }
        outcome
    }

    fn score<'a>(
        &'a self,
        cfg: &Config,
        root: &Path,
        db: &Database,
        all_pages: bool,
        counts: &mut BTreeMap<DecisionKind, EvidenceCount>,
    ) -> Result<Row<'a>> {
        let (default_limit, default_budget) = recall::decision_defaults(self.deep);
        let opts = SearchOptions {
            query: self.query.clone(),
            cwd: Some(self.cwd.clone()),
            agent: self.agent.clone(),
            since: self.since.clone(),
            limit: self.limit.unwrap_or(default_limit),
            ..Default::default()
        };
        let budget = self.max_tokens.unwrap_or(default_budget);
        let status = self.expected_status.is_some();
        let report = if all_pages {
            recall::all_decision_pages(cfg, root, &opts, budget, status)?
        } else {
            recall::decision_page(cfg, root, &opts, budget, status, None)?
        };
        let events = &report.events;
        let mut matched = 0;
        let mut not_selected = 0;
        let mut wrong_kind = 0;
        for rule in &self.required {
            let group = counts
                .entry(rule.kind.expect("required rules validated"))
                .or_default();
            group.required += 1;
            if events.iter().any(|e| rule.matches(e)) {
                matched += 1;
                group.matched += 1;
            } else if rule
                .session_id
                .as_deref()
                .is_some_and(|id| !report.selected(id))
            {
                not_selected += 1;
            } else if events.iter().any(|e| rule.matches_source(e)) {
                wrong_kind += 1;
            }
        }
        let forbidden_hits = events
            .iter()
            .filter(|e| self.forbidden.iter().any(|r| r.matches(e)))
            .count();
        let verified = report.verified_references(db)?;
        let outcome = if verified != events.len() {
            "invalid_reference"
        } else if self.no_answer && !events.is_empty() {
            "false_positive"
        } else if forbidden_hits > 0 {
            "forbidden"
        } else if report.truncated && (all_pages || self.no_answer || !self.forbidden.is_empty()) {
            "incomplete"
        } else if matched != self.required.len() {
            "missing_evidence"
        } else if let Some(expected) = self.expected_status {
            self.status_outcome(&report, expected)
        } else if self.ordered && !self.in_order(events.iter()) {
            "unconfirmed_order"
        } else {
            "ok"
        };
        Ok(Row {
            id: &self.id,
            outcome,
            required: self.required.len(),
            matched,
            not_selected,
            wrong_kind,
            not_shown: self.required.len() - matched - not_selected - wrong_kind,
            forbidden_hits,
            pages: report.pages,
            references: events.len(),
            verified,
            truncated: report.truncated,
        })
    }
}

pub(crate) fn run(
    cfg: &Config,
    root: &Path,
    file: &Path,
    rounds: u8,
    strict: bool,
    json: bool,
    all_pages: bool,
) -> Result<ExitCode> {
    let suite = Suite::<Case>::read(file)?;
    let mut labels = HashSet::new();
    for (i, c) in suite.cases.iter().enumerate() {
        validate_label(&c.id, &mut labels, i + 1)?;
        c.validate(i + 1)?;
    }
    let _guard = active_snapshot(root)?;
    let snapshot = recall::IndexSnapshot::read(cfg, root)?;
    let db = Database::open_readonly(root)?;
    let mut counts = BTreeMap::new();
    let mut rows = Vec::new();
    let mut requests = Vec::new();
    for c in &suite.cases {
        rows.push(c.score(cfg, root, &db, all_pages, &mut counts)?);
        requests.push(json!({"name":"engram_decisions","arguments":{
            "query":c.query,"cwd":c.cwd,"agent":c.agent,"since":c.since,
            "deep":c.deep,"status":c.expected_status.is_some(),"limit":c.limit,"max_tokens":c.max_tokens}}));
    }
    let latency = measure(cfg, root, &requests, rounds)?;
    let total = rows.len();
    let passed = rows.iter().filter(|r| r.outcome == "ok").count();
    let required = rows.iter().map(|r| r.required).sum::<usize>();
    let matched = rows.iter().map(|r| r.matched).sum::<usize>();
    let not_selected = rows.iter().map(|r| r.not_selected).sum::<usize>();
    let wrong_kind = rows.iter().map(|r| r.wrong_kind).sum::<usize>();
    let not_shown = rows.iter().map(|r| r.not_shown).sum::<usize>();
    let pages = rows.iter().map(|r| r.pages).sum::<usize>();
    let references = rows.iter().map(|r| r.references).sum::<usize>();
    let verified = rows.iter().map(|r| r.verified).sum::<usize>();
    let forbidden_hits = rows.iter().map(|r| r.forbidden_hits).sum::<usize>();
    let negatives = suite.cases.iter().filter(|c| c.no_answer).count();
    let false_positives = rows
        .iter()
        .filter(|r| r.outcome == "false_positive")
        .count();
    if json {
        let data = json!({"version":1,"mode":"decisions","engram_version":env!("CARGO_PKG_VERSION"),"rounds":rounds,"all_pages":all_pages,
            "checked_at":snapshot.checked_at,"has_unindexed_changes":snapshot.has_unindexed_changes,
            "summary":{"total":total,"passed":passed,"negatives":negatives,"false_positives":false_positives,
            "required":required,"matched":matched,"by_kind":counts,"forbidden_hits":forbidden_hits,
            "not_selected":not_selected,"wrong_kind":wrong_kind,"not_shown":not_shown,
            "pages":pages,"references":references,"verified":verified,
            "mcp_decisions_scope":"first_page","mcp_decisions_ms":latency},"cases":rows});
        writeln_stdout(&serde_json::to_string_pretty(&data)?)?;
    } else {
        let scope = if all_pages { "全部页" } else { "仅首页" };
        writeln_stdout(&format!("{}决策评测通过 {passed}/{total} ｜ {scope} 共 {pages} 页 ｜ 证据 {matched}/{required} ｜ 禁止事件 {forbidden_hits} ｜ 引用 {verified}/{references} ｜ 误命中 {false_positives}/{negatives}",snapshot.notice()))?;
        for (kind, group) in counts {
            writeln_stdout(&format!(
                "{} {}/{}",
                kind.label(),
                group.matched,
                group.required
            ))?;
        }
        writeln_stdout(&format!(
            "MCP 决策追溯首页（进程内，{} 次） p50 {:.2} ms ｜ p95 {:.2} ms",
            latency.samples, latency.p50, latency.p95
        ))?;
        for r in rows.iter().filter(|r| r.outcome != "ok") {
            writeln_stdout(&format!(
                "{} ｜ {} ｜ {} 页 ｜ 证据 {}/{} ｜ 会话未入选 {} ｜ 类别不符 {} ｜ 原文未显示 {}",
                r.id,
                r.outcome,
                r.pages,
                r.matched,
                r.required,
                r.not_selected,
                r.wrong_kind,
                r.not_shown
            ))?;
        }
    }
    Ok(if strict && passed < total {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
