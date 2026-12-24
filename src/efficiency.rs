//! Opt-in comparison against reading the distinct archived messages in full.
//! No lookup history or user text is persisted. A fingerprint is an assertion
//! by the caller that it still holds this exact, scoped rendered answer.
use crate::{
    config::Config,
    db::Database,
    extract::est_tokens,
    recall::{self, SearchOptions},
};
use anyhow::{ensure, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Default, Serialize)]
pub struct Cost {
    pub sessions: usize,
    pub archive_tokens: u64,
    pub returned_tokens: u64,
    pub overhead_tokens: u64,
    pub net_tokens: i64,
    pub archive_by_agent: BTreeMap<String, u64>,
}

#[derive(Serialize)]
pub struct Usage {
    pub fingerprint: String,
    pub unchanged: bool,
    pub full_tokens: usize,
    #[serde(flatten)]
    pub cost: Cost,
}

#[derive(Serialize)]
pub struct Replay {
    pub has_unindexed_changes: bool,
    pub calls: usize,
    pub repeats: usize,
    pub repeated_tokens: u64,
    #[serde(flatten)]
    pub cost: Cost,
}

pub fn validate_known(token: &str) -> Result<()> {
    ensure!(
        token.len() == 32
            && token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "if_known must be a 32-character lowercase hex fingerprint"
    );
    Ok(())
}

fn cost(
    cfg: &Config,
    root: &Path,
    ids: BTreeSet<&str>,
    calls: usize,
    returned_tokens: u64,
) -> Result<Cost> {
    let overhead_tokens = cfg
        .gate
        .overhead_tokens
        .checked_mul(calls)
        .and_then(|value| i64::try_from(value).ok())
        .ok_or_else(|| anyhow::anyhow!("configured overhead is too large"))?;
    let mut cost = Cost {
        returned_tokens,
        overhead_tokens: overhead_tokens as u64,
        ..Cost::default()
    };
    if !ids.is_empty() {
        // Same per-session estimate as the gate. Never count alternative sources
        // of the same session or deserialize full histories just for metering.
        let db = Database::open_readonly(root)?;
        let mut stmt = db.conn.prepare(
            "SELECT agent, count(*), sum(tokens) FROM sessions
             WHERE canonical_id IN (SELECT value FROM json_each(?1)) GROUP BY agent",
        )?;
        let mut rows = stmt.query([serde_json::to_string(&ids)?])?;
        while let Some(row) = rows.next()? {
            let tokens: u64 = row.get(2)?;
            cost.sessions += row.get::<_, usize>(1)?;
            cost.archive_tokens = cost
                .archive_tokens
                .checked_add(tokens)
                .ok_or_else(|| anyhow::anyhow!("archive estimate overflow"))?;
            cost.archive_by_agent.insert(row.get(0)?, tokens);
        }
        ensure!(cost.sessions == ids.len(), "incomplete source accounting");
    }
    cost.net_tokens = i64::try_from(
        cost.archive_tokens as i128 - returned_tokens as i128 - overhead_tokens as i128,
    )?;
    Ok(cost)
}

/// Caller holds the read gate across rendering and measurement.
pub fn measure(
    cfg: &Config,
    root: &Path,
    scope: &str,
    text: &mut String,
    ids: Vec<&str>,
    known: Option<&str>,
) -> Result<Usage> {
    if let Some(token) = known {
        validate_known(token)?;
    }
    let mut hash = Sha256::new();
    let scope = recall::scope_key(cfg, scope);
    // The CLI and MCP may reach the same archive through different symlinks.
    let archive = root.canonicalize()?;
    hash.update(archive.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update((scope.len() as u64).to_le_bytes());
    hash.update(scope);
    hash.update(text.as_bytes());
    let fingerprint = hex::encode(hash.finalize())[..32].to_owned();
    let full_tokens = est_tokens(text);
    let marker = "本次返回内容未变。\n";
    let unchanged = known == Some(&fingerprint)
        && full_tokens > est_tokens(marker)
        && !recall::IndexSnapshot::read(cfg, root)?.has_unindexed_changes;
    let sources = if unchanged {
        *text = marker.to_owned();
        BTreeSet::new()
    } else {
        ids.into_iter().collect()
    };
    let cost = cost(cfg, root, sources, 1, est_tokens(text) as u64)?;
    Ok(Usage {
        fingerprint,
        unchanged,
        full_tokens,
        cost,
    })
}

/// Replay normal context calls in one read snapshot. Charge each full reply
/// (including misses), but count a shared source only once across all calls.
pub fn replay(
    cfg: &Config,
    root: &Path,
    mut opts: SearchOptions,
    queries: Vec<String>,
    budget: usize,
) -> Result<Replay> {
    ensure!(
        (1..=64).contains(&queries.len()),
        "expected 1 to 64 queries"
    );
    let calls = queries.len();
    let mut ids = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let (mut returned, mut repeats, mut repeated_tokens) = (0, 0, 0);
    for query in queries {
        ensure!(query.chars().count() <= 512, "query exceeds 512 characters");
        opts.query = query;
        let report = recall::project_context(cfg, root, &opts, budget)?;
        let text = report.render(budget);
        let size = est_tokens(&text) as u64;
        if !seen.insert(Sha256::digest(text.as_bytes())) {
            repeats += 1;
            repeated_tokens += size;
        }
        returned += size;
        ids.extend(report.source_ids().into_iter().map(str::to_owned));
    }
    let cost = cost(
        cfg,
        root,
        ids.iter().map(String::as_str).collect(),
        calls,
        returned,
    )?;
    Ok(Replay {
        has_unindexed_changes: recall::IndexSnapshot::read(cfg, root)?.has_unindexed_changes,
        calls,
        repeats,
        repeated_tokens,
        cost,
    })
}

pub struct ContextAnswer {
    pub text: String,
    pub sources: Vec<String>,
}

pub fn context_answer(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    budget: usize,
    brief: bool,
) -> Result<ContextAnswer> {
    let answer = if brief {
        let report = recall::project_brief(cfg, root, opts, budget)?;
        ContextAnswer {
            text: report.render(budget),
            sources: report.source_ids().into_iter().map(str::to_owned).collect(),
        }
    } else {
        let report = recall::project_context(cfg, root, opts, budget)?;
        ContextAnswer {
            text: report.render(budget),
            sources: report.source_ids().into_iter().map(str::to_owned).collect(),
        }
    };
    Ok(answer)
}
