use crate::bindings::Bindings;
use crate::config::{workspace_root, Config};
use crate::db::Database;
use anyhow::Result;
use rusqlite::types::Value as SqlValue;
use std::collections::BTreeMap;

pub fn workspace_matches(cfg: &Config, filter: &str, cwd: &str) -> bool {
    Workspace::new(cfg, filter).matches(cwd)
}

pub(super) enum Workspace {
    All,
    Roots(Vec<String>),
    Segment(String),
}

impl Workspace {
    pub(super) fn new(cfg: &Config, filter: &str) -> Self {
        let filter = filter.trim();
        if filter.is_empty() {
            return Self::All;
        }
        let name = filter.trim_end_matches(['/', '\\']);
        if let Some((_, paths)) = cfg
            .workspace_aliases
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            return Self::Roots(paths.iter().filter_map(|p| workspace_root(p)).collect());
        }
        let path = filter.replace('\\', "/");
        if matches!(path.as_str(), "." | "..") || path.starts_with("./") || path.starts_with("../")
        {
            let root = std::env::current_dir()
                .ok()
                .and_then(|dir| workspace_root(dir.join(path).to_str()?));
            return Self::Roots(root.into_iter().collect());
        }
        if path.starts_with('/')
            || path == "~"
            || path.starts_with("~/")
            || matches!(path.as_bytes(), [_, b':', b'/', ..])
        {
            return Self::Roots(workspace_root(&path).into_iter().collect());
        }
        Self::Segment(format!(
            "/{}/",
            path.trim_end_matches('/').to_ascii_lowercase()
        ))
    }

    fn matches(&self, cwd: &str) -> bool {
        match self {
            Self::All => true,
            Self::Roots(roots) => workspace_root(cwd)
                .is_some_and(|path| roots.iter().any(|root| path.starts_with(root))),
            Self::Segment(segment) => {
                format!("/{}/", cwd.replace('\\', "/").to_ascii_lowercase()).contains(segment)
            }
        }
    }

    pub(super) fn exact(&self, cwd: &str) -> bool {
        match self {
            Self::All => false,
            Self::Roots(roots) => workspace_root(cwd).is_some_and(|path| roots.contains(&path)),
            Self::Segment(segment) => cwd
                .replace('\\', "/")
                .trim_matches('/')
                .eq_ignore_ascii_case(segment.trim_matches('/')),
        }
    }

    /// Resolve distinct indexed directory names once. SQL can then match the
    /// stored values exactly, without a second path-normalization implementation.
    pub(super) fn scope(&self, db: &Database, bindings: &Bindings) -> Result<Option<Scope>> {
        if matches!(self, Self::All) {
            return Ok(None);
        }
        let mut stmt = db
            .conn
            .prepare("SELECT DISTINCT cwd FROM sessions WHERE cwd <> ''")?;
        let mut dirs = Vec::new();
        for row in stmt.query_map([], |row| row.get::<_, String>(0))? {
            let cwd = row?;
            if self.matches(&cwd) {
                dirs.push(cwd);
            }
        }
        let manual: BTreeMap<_, _> = bindings
            .iter()
            .map(|(id, cwd)| (id, self.matches(cwd)))
            .collect();
        Ok(Some(Scope {
            directories: serde_json::to_string(&dirs)?,
            manual: if manual.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&manual)?)
            },
        }))
    }
}

pub(super) struct Scope {
    directories: String,
    // Only overridden IDs are needed, independent of total archive size.
    manual: Option<String>,
}

impl Scope {
    pub(super) fn clause(&self, params: &mut Vec<SqlValue>) -> String {
        params.push(SqlValue::Text(self.directories.clone()));
        let indexed = format!("s.cwd IN (SELECT value FROM json_each(?{}))", params.len());
        let Some(manual) = &self.manual else {
            return indexed;
        };
        params.push(SqlValue::Text(manual.clone()));
        let n = params.len();
        // Remove all overridden IDs from the native scope, then include just
        // the matching assignments. Do this before scoring, LIMIT and OFFSET.
        format!(
            "(({indexed} AND s.canonical_id NOT IN (SELECT key FROM json_each(?{n})))
                OR s.canonical_id IN (SELECT key FROM json_each(?{n}) WHERE value = 1))"
        )
    }
}

/// Diagnose the selected scope without running the query in another project.
/// Only aggregate assignment state is exposed, never a title or a path.
pub(super) fn empty_hint(
    db: &Database,
    bindings: &Bindings,
    filters: &super::SearchFilters<'_>,
    opts: &super::SearchOptions,
) -> Result<String> {
    if opts.offset > 0 {
        return Ok("本页没有更多结果。\n".into());
    }
    let mut hint = String::new();
    let filtered =
        filters.agent.is_some() || filters.range.since.is_some() || filters.tag.is_some();
    let mut has_project = true;
    if let Some(scope) = &filters.scope {
        let mut args = Vec::new();
        let clause = scope.clause(&mut args);
        has_project = db.conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM sessions s WHERE {clause})"),
            rusqlite::params_from_iter(&args),
            |r| r.get(0),
        )?;
        if !has_project {
            hint.push_str("该目录下没有已归属会话，可用 workspace related 检查迁移线索。\n");
        }
    }
    if has_project && filtered && super::recent_sessions(db, filters, 1, 0)?.is_empty() {
        hint.push_str("当前筛选范围内没有会话，请核对日期、客户端或标签。\n");
    } else if has_project && opts.role.is_some() {
        hint.push_str("指定角色下没有匹配消息。\n");
    }
    if filters.scope.is_some() {
        let missing: bool = db.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE cwd = ''
             AND (?1 IS NULL OR lower(agent)=lower(?1))
             AND canonical_id NOT IN (SELECT value FROM json_each(?2)))",
            (filters.agent, bindings.active_ids_json()?),
            |r| r.get(0),
        )?;
        if missing {
            hint.push_str("库中另有未归属会话，可用 workspace review 核对。\n");
        }
    }
    Ok(hint)
}
