//! Read-only migration hints. Never follow a path from the archive, infer a
//! project from a basename, or transitively join unrelated directories.
use super::{directory, evidence, list_records, normalize, Bindings, Config, Database, KbReadLock};
use crate::{privacy::Policy, redact::Redactor};
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Default, Serialize)]
pub struct RelatedDirectory {
    pub cwd: String,
    pub aliases: Vec<String>,
    pub rebindings: usize,
    pub source_copies: usize,
    pub sessions: usize,
}

// Both paths have already been normalized and generic roots excluded.
fn inside(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

pub fn related(
    cfg: &Config,
    root: &Path,
    cwd: &str,
    agent: Option<&str>,
) -> Result<Vec<RelatedDirectory>> {
    let _guard = KbReadLock::acquire(root)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let bindings = Bindings::load(&db)?;
    let privacy = Policy::load(root)?;
    let eligible = |path: &str| !evidence::generic(path) && !privacy.project(path);
    let mut aliases = BTreeMap::new();
    for (name, values) in &cfg.workspace_aliases {
        if name.chars().any(char::is_control) || !Redactor::scan(name).is_empty() {
            continue;
        }
        let paths = values
            .iter()
            .filter_map(|path| normalize(path).ok())
            .filter(|p| eligible(p))
            .collect::<BTreeSet<_>>();
        aliases.insert(name, paths);
    }
    let name = cwd.trim().trim_end_matches(['/', '\\']);
    let roots = match aliases
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
    {
        Some((_, values)) => values.clone(),
        None => BTreeSet::from([directory(cfg, cwd)?]),
    };
    ensure!(
        !roots.is_empty() && roots.iter().all(|p| eligible(p)),
        "expected a specific project directory"
    );
    let mut candidates = BTreeMap::<String, RelatedDirectory>::new();
    for (name, paths) in aliases {
        if paths.len() > 1 && !paths.is_disjoint(&roots) {
            for path in paths {
                if roots.len() > 1 || !roots.contains(&path) {
                    candidates
                        .entry(path)
                        .or_default()
                        .aliases
                        .push(name.clone());
                }
            }
        }
    }

    // Multi-root aliases also show moves between their own component roots.
    let selected = |path: &str| roots.iter().rev().find(|p| inside(path, p));
    let peers = |left: &str, right: &str| {
        let parse = |raw| evidence::directory(raw).filter(|p| eligible(p));
        let (Some(a), Some(b)) = (parse(left), parse(right)) else {
            return Vec::new();
        };
        match (selected(&a), selected(&b)) {
            (Some(_), None) => vec![b],
            (None, Some(_)) => vec![a],
            (Some(first), Some(second)) if first != second => vec![first.clone(), second.clone()],
            _ => Vec::new(),
        }
    };
    let mut counts = BTreeMap::<String, usize>::new();
    for item in list_records(&db, &bindings, false, agent)? {
        if !item.available || item.general {
            continue;
        }
        for path in peers(&item.original_cwd, &item.cwd) {
            candidates.entry(path).or_default().rebindings += 1;
        }
        *counts.entry(item.cwd).or_default() += 1;
    }

    let agent = agent.unwrap_or_default().trim().to_ascii_lowercase();
    let mut copies = db.conn.prepare(
        "SELECT s.canonical_id, s.cwd, r.cwd FROM sessions s
         JOIN source_records r USING (canonical_id)
         WHERE s.cwd <> '' AND r.cwd <> '' AND s.cwd <> r.cwd
           AND (?1 = '' OR lower(s.agent) = ?1)",
    )?;
    let mut seen = BTreeSet::new();
    let mut rows = copies.query([&agent])?;
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        if bindings.get(id) == Some("") {
            continue;
        }
        for path in peers(row.get_ref(1)?.as_str()?, row.get_ref(2)?.as_str()?) {
            if seen.insert((id.to_owned(), path.clone())) {
                candidates.entry(path).or_default().source_copies += 1;
            }
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    // Count current effective directories, not duplicate copies or old source
    // paths of general and manually moved conversations.
    let mut totals = db.conn.prepare(
        "SELECT cwd, count(*) FROM sessions WHERE cwd <> ''
         AND canonical_id NOT IN (SELECT value FROM json_each(?1))
         AND (?2 = '' OR lower(agent) = ?2) GROUP BY cwd",
    )?;
    let mut rows = totals.query([bindings.active_ids_json()?, agent])?;
    while let Some(row) = rows.next()? {
        if let Some(cwd) = evidence::directory(row.get_ref(0)?.as_str()?) {
            *counts.entry(cwd).or_default() += row.get::<_, usize>(1)?;
        }
    }
    let mut out = Vec::with_capacity(candidates.len());
    for (cwd, mut item) in candidates {
        let prefix = format!("{cwd}/");
        item.sessions = counts.get(&cwd).copied().unwrap_or_default()
            + counts
                .range(prefix.clone()..)
                .take_while(|(path, _)| path.starts_with(&prefix))
                .map(|(_, count)| count)
                .sum::<usize>();
        item.cwd = cwd;
        out.push(item);
    }
    Ok(out)
}
