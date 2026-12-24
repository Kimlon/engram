//! A review is a proposal. Only selected rows that still refer to the
//! reviewed, unassigned session may change the local bindings.
use super::{
    evidence, list_records, normalize, valid_id, Assignment, Bindings, Database, KbLockGuard,
    KbReadLock, ReviewDirectory, WorkspaceRecord,
};
use crate::builder::format_ymdhms;
use crate::db::clip_str;
use crate::redact::Redactor;
use anyhow::{ensure, Context, Result};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    version: u32,
    pub sessions: Vec<ReviewItem>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewItem {
    pub session_id: String,
    pub ended_at: String,
    pub title: String,
    pub request: String,
    pub status: String,
    pub observations: usize,
    pub distinct: usize,
    /// Display only. Older checklists contain just the proposed cwd.
    #[serde(default)]
    pub directories: Vec<ReviewDirectory>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub cwd: Option<String>,
    /// Must be explicitly set; a missing directory alone is never approval.
    #[serde(default)]
    pub general: bool,
    pub approved: bool,
    content_hash: String,
}

pub fn review(root: &Path, agent: Option<&str>) -> Result<Review> {
    let _lock = KbReadLock::acquire(root)?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let missing = list_records(&db, &Bindings::load(&db)?, true, agent)?;
    let privacy = crate::privacy::Policy::load(root)?;
    let mut evidence = evidence::collect(&db, &missing)?;
    let mut lookup = db.conn.prepare(
        "SELECT end_ts, coalesce(json_extract(prompts_json, '$[0]'), ''), content_hash
         FROM sessions WHERE canonical_id=?1",
    )?;
    let mut sessions = Vec::with_capacity(missing.len());
    for item in missing {
        let (ended, prompt, content_hash): (f64, String, String) = lookup
            .query_row([&item.session_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        let hint = evidence
            .remove(&item.session_id)
            .unwrap_or_default()
            .respect_exclusions(&privacy)
            .hint();
        let request = clip_str(&Redactor::redact_inplace(&prompt), 160);
        sessions.push(ReviewItem {
            session_id: item.session_id,
            ended_at: format_ymdhms(ended),
            title: item.title,
            request: request.split_whitespace().collect::<Vec<_>>().join(" "),
            status: hint.status.to_owned(),
            observations: hint.observations,
            distinct: hint.distinct,
            directories: hint.directories,
            cwd: hint.candidate,
            general: false,
            approved: false,
            content_hash,
        });
    }
    Ok(Review {
        version: 1,
        sessions,
    })
}

pub fn apply_review(root: &Path, review: Review, confirm: bool) -> Result<Vec<WorkspaceRecord>> {
    ensure!(review.version == 1, "unsupported review version");
    let _writer = confirm.then(|| KbLockGuard::acquire(root)).transpose()?;
    let _reader = (!confirm).then(|| KbReadLock::acquire(root)).transpose()?;
    let db = Database::open_readonly(root)?;
    db.ensure_consistent_for_read(root)?;
    let mut data = Bindings::load(&db)?;
    let mut seen = HashSet::new();
    let privacy = crate::privacy::Policy::load(root)?;
    let mut changes = Vec::new();
    let mut lookup = db.conn.prepare(
        "SELECT title, cwd FROM sessions WHERE canonical_id = ?1
           AND content_hash = ?2 AND trim(cwd) = ''",
    )?;
    for (i, row) in review.sessions.into_iter().enumerate() {
        let n = i + 1;
        let id = row.session_id;
        ensure!(seen.insert(id.clone()), "row {n}: duplicate session ID");
        if !row.approved {
            continue;
        }
        ensure!(valid_id(&id), "row {n}: invalid session ID");
        let assignment = if row.general {
            ensure!(row.cwd.is_none(), "row {n}: general requires a null cwd");
            Assignment::General
        } else {
            let path = row.cwd.context(format!("row {n}: missing workspace"))?;
            let cwd = normalize(&path).with_context(|| format!("row {n}"))?;
            ensure!(
                !privacy.project(&cwd),
                "row {n}: workspace excluded by privacy rules"
            );
            Assignment::Directory(cwd)
        };
        ensure!(
            data.get(&id).is_none(),
            "row {n}: already assigned; review again"
        );
        let (title, original): (String, String) = lookup
            .query_row([&id, &row.content_hash], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .with_context(|| {
                format!("row {n}: missing, assigned or changed session; review again")
            })?;
        data.assign(&id, Some(assignment), false);
        changes.push(data.record(id, title, original, true));
    }
    if confirm && !changes.is_empty() {
        data.save(&db)?;
    }
    Ok(changes)
}
