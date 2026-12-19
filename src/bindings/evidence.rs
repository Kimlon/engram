use super::{normalize, WorkspaceRecord};
use crate::config::workspace_root;
use crate::db::Database;
use anyhow::{ensure, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewDirectory {
    pub cwd: String,
    pub observations: usize,
}

pub(super) struct Hint {
    pub(super) candidate: Option<String>,
    pub(super) status: &'static str,
    pub(super) observations: usize,
    pub(super) distinct: usize,
    pub(super) directories: Vec<ReviewDirectory>,
}

#[derive(Default)]
pub(super) struct Evidence {
    paths: BTreeMap<String, usize>,
    unavailable: bool,
    empty_source: bool,
}

impl Evidence {
    pub(super) fn hint(self) -> Hint {
        let distinct = self.paths.len();
        let observations = self.paths.values().sum();
        let unavailable = self.unavailable || (self.empty_source && distinct > 0);
        let directories: Vec<_> = self
            .paths
            .into_iter()
            .filter(|(cwd, _)| !unavailable && !generic(cwd))
            .map(|(cwd, observations)| ReviewDirectory { cwd, observations })
            .collect();
        // A hidden directory still counts towards a conflict.
        let (status, candidate) = if unavailable {
            ("unavailable", None)
        } else if distinct > 1 {
            ("conflict", None)
        } else if let Some(item) = directories.first() {
            ("candidate", Some(item.cwd.clone()))
        } else if distinct == 1 {
            ("generic", None)
        } else {
            ("none", None)
        };
        Hint {
            candidate,
            status,
            observations,
            distinct,
            directories,
        }
    }
}

pub(crate) fn generic(cwd: &str) -> bool {
    let path = Path::new(cwd);
    let parts: Vec<_> = cwd.split('/').collect();
    // Histories may have come from another machine or operating system.
    if matches!(
        parts.as_slice(),
        ["", ""]
            | ["", "", _, _]
            | ["", "home" | "Users" | "root"]
            | ["", "home" | "Users", _]
            | ["", "var", "root"]
            | ["", "tmp", ..]
            | ["", "private", "tmp", ..]
            | ["", "var", "tmp" | "folders", ..]
            | ["", "private", "var", "tmp" | "folders", ..]
    ) {
        return true;
    }
    if matches!(cwd.as_bytes(), [_, b':', b'/', ..])
        && matches!(
            parts.as_slice(),
            [_, "" | "users"]
                | [_, "users", _]
                | [_, "tmp" | "temp", ..]
                | [_, "windows", "temp", ..]
                | [_, "users", _, "appdata", "local", "temp", ..]
        )
    {
        return true;
    }
    let root = |dir: &Path| workspace_root(dir.to_str()?);
    dirs::home_dir()
        .and_then(|home| root(&home))
        .is_some_and(|home| path == Path::new(&home))
        || root(&std::env::temp_dir()).is_some_and(|tmp| path.starts_with(tmp))
}

pub(crate) fn directory(raw: &str) -> Option<String> {
    // Unlike a bind request, evidence must already be absolute. Never expand
    // a source machine's ~ or relative paths against this process.
    if raw.starts_with('/')
        || raw.starts_with(r"\\")
        || matches!(raw.as_bytes(), [_, b':', b'/' | b'\\', ..])
    {
        normalize(raw).ok()
    } else {
        None
    }
}

fn history(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("thread_history_"))
        .and_then(|s| s.strip_suffix(".sqlite"))
        .is_some_and(|version| !version.is_empty())
}

fn read_history(path: &Path, ids: &[String]) -> Result<HashMap<String, Evidence>> {
    ensure!(
        path.is_absolute() && fs::symlink_metadata(path)?.is_file(),
        "invalid history file"
    );
    let suffix = |ext: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(ext);
        name
    };
    let wal = suffix("-wal");
    let shm = suffix("-shm");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    // SQLite can create WAL sidecars even on a read-only connection. Use an
    // immutable reader only for a quiet file, never to bypass a live WAL.
    let live = Path::new(&wal).try_exists()? || Path::new(&shm).try_exists()?;
    let conn = if live {
        ensure!(
            fs::symlink_metadata(&wal)?.is_file() && fs::symlink_metadata(&shm)?.is_file(),
            "incomplete history WAL"
        );
        Connection::open_with_flags(path, flags)?
    } else {
        ensure!(
            !Path::new(&suffix("-journal")).try_exists()?,
            "history in use"
        );
        let encoded = path
            .to_string_lossy()
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23");
        Connection::open_with_flags(
            format!("file:{encoded}?mode=ro&immutable=1"),
            flags | OpenFlags::SQLITE_OPEN_URI,
        )?
    };
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA busy_timeout=1000;")?;
    let table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE schema='main' AND name='thread_items' AND type='table')",
        [], |r| r.get(0))?;
    ensure!(table, "missing history table");

    // json_each visits top-level fields only. A bad item or missing/non-text
    // cwd produces NULL for its thread, never a silently discarded vote.
    let mut stmt = conn.prepare(
        "SELECT t.thread_id, CASE WHEN f.type='text' THEN f.value END, count(*)
         FROM main.thread_items t
         LEFT JOIN json_each(CASE WHEN typeof(t.item_json)='text' AND json_valid(t.item_json)
                                  THEN t.item_json ELSE '{}' END) f ON f.key='cwd'
         WHERE t.item_type COLLATE BINARY='commandExecution'
           AND t.thread_id COLLATE BINARY IN (SELECT value FROM json_each(?1))
         GROUP BY t.thread_id COLLATE BINARY, 2",
    )?;
    let mut rows = stmt.query([serde_json::to_string(ids)?])?;
    let mut evidence = HashMap::<String, Evidence>::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let item = evidence.entry(id).or_default();
        if let Some(cwd) = row
            .get::<_, Option<String>>(1)?
            .as_deref()
            .and_then(directory)
        {
            *item.paths.entry(cwd).or_default() += row.get::<_, usize>(2)?;
        } else {
            item.unavailable = true;
        }
    }
    if !live {
        ensure!(
            !Path::new(&wal).try_exists()? && !Path::new(&suffix("-journal")).try_exists()?,
            "history changed"
        );
    }
    Ok(evidence)
}

pub(super) fn collect(
    db: &Database,
    missing: &[WorkspaceRecord],
) -> Result<HashMap<String, Evidence>> {
    let targets: Vec<_> = missing
        .iter()
        .filter(|r| {
            r.available
                && !r.bound
                && r.cwd.trim().is_empty()
                && (r.session_id.starts_with("codex:") || r.session_id.starts_with("antigravity:"))
        })
        .map(|r| &r.session_id)
        .collect();
    if targets.is_empty() {
        return Ok(HashMap::new());
    }
    let mut sources = HashMap::<String, Vec<String>>::new();
    let mut evidence = HashMap::<String, Evidence>::new();
    let mut stmt = db.conn.prepare(
        "SELECT canonical_id, native_id, source_path, agent FROM source_records
         WHERE agent IN ('codex','antigravity') AND canonical_id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = stmt.query([serde_json::to_string(&targets)?])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(2)?;
        let canonical: String = row.get(0)?;
        let native: String = row.get(1)?;
        let agent: String = row.get(3)?;
        if native.is_empty() || canonical.split_once(':') != Some((agent.as_str(), native.as_str()))
        {
            evidence.entry(canonical).or_default().unavailable = true;
            continue;
        }
        if agent == "antigravity" {
            let item = evidence.entry(canonical).or_default();
            let path = Path::new(&path);
            let sid = path
                .ancestors()
                .nth(3)
                .and_then(Path::file_name)
                .and_then(|s| s.to_str());
            if sid != Some(native.as_str()) {
                item.unavailable = true;
                continue;
            }
            match crate::adapters::antigravity_directories(path) {
                Err(_) => item.unavailable = true,
                Ok(paths) => {
                    item.empty_source |= paths.is_empty();
                    for cwd in paths {
                        *item.paths.entry(cwd).or_default() += 1;
                    }
                }
            }
        } else if history(Path::new(&path)) {
            sources.entry(path).or_default().push(native);
        }
    }
    for (path, ids) in sources {
        let mut result = read_history(Path::new(&path), &ids);
        for id in ids {
            let total = evidence.entry(format!("codex:{id}")).or_default();
            // Keep failures local to the source. Never include raw SQLite
            // errors, commands or the history filename in a recommendation.
            match result.as_mut() {
                Err(_) => total.unavailable = true,
                Ok(found) => match found.remove(&id) {
                    None => total.empty_source = true,
                    Some(item) => {
                        total.unavailable |= item.unavailable;
                        for (cwd, count) in item.paths {
                            *total.paths.entry(cwd).or_default() += count;
                        }
                    }
                },
            }
        }
    }
    Ok(evidence)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history_db(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE thread_items(thread_id TEXT COLLATE NOCASE, item_type TEXT, item_json TEXT);",
        ).unwrap();
        db
    }

    #[test]
    fn exact_threads_only_and_no_sidecars_created_for_closed_wal() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("thread_history_1.sqlite");
        let db = history_db(&path);
        db.execute_batch(r#"
            INSERT INTO thread_items VALUES
              ('a','commandExecution','{"cwd":"/work/demo","command":"cd /wrong","metadata":{"cwd":"/wrong"}}'),
              ('a','agentMessage','{"cwd":"/wrong"}'),
              ('A','commandExecution','{"cwd":"/wrong"}'),
              ('b','commandExecution','{"cwd":"/work/demo"}'),
              ('b','commandExecution','{"cwd":"/"}'),
              ('x','commandExecution','{"cwd":"/work/x"}');
        "#).unwrap();
        let ids = ["a".into(), "b".into()];
        let check = || {
            let mut result = read_history(&path, &ids).unwrap();
            let a = result.remove("a").unwrap().hint();
            assert_eq!(a.candidate.as_deref(), Some("/work/demo"));
            assert_eq!(a.observations, 1);
            let b = result.remove("b").unwrap().hint();
            assert_eq!((b.status, b.distinct), ("conflict", 2));
            assert!(result.is_empty());
        };
        check();
        drop(db);
        let before = fs::read(&path).unwrap();
        check();
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
        assert!(before == fs::read(&path).unwrap());
    }

    #[test]
    fn unsafe_evidence_prevents_a_partial_recommendation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("thread_history_1.sqlite");
        let db = history_db(&path);
        for raw in [
            "{",
            "{}",
            r#"{"cwd":null}"#,
            r#"{"cwd":42}"#,
            r#"{"cwd":"/work/secret=DemoKey77!"}"#,
            r#"{"cwd":"./relative"}"#,
            r#"{"cwd":"/work/demo\u0000hidden"}"#,
            r#"{"cwd":"~/repo"}"#,
            r#"{"data":{"cwd":"/nested"}}"#,
        ] {
            db.execute_batch("DELETE FROM thread_items").unwrap();
            db.execute(
                r#"INSERT INTO thread_items VALUES
                  ('a','commandExecution','{"cwd":"/work/demo"}'),
                  ('a','commandExecution',?1)"#,
                [raw],
            )
            .unwrap();
            let hint = read_history(&path, &["a".into()])
                .unwrap()
                .remove("a")
                .unwrap()
                .hint();
            assert_eq!(hint.status, "unavailable", "{raw}");
            assert!(hint.candidate.is_none());
            assert!(hint.directories.is_empty());
            assert_eq!((hint.distinct, hint.observations), (1, 1));
        }
    }

    #[test]
    fn antigravity_evidence_belongs_to_the_indexed_session_only() {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::open(&temp.path().join("kb")).unwrap();
        let path = temp
            .path()
            .join("other/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","tool_calls":[{"name":"run_command","args":{"cwd":"/work/demo"}}]}"#).unwrap();
        db.conn.execute(
            "INSERT INTO source_records(source_path, canonical_id, native_id, agent, source_priority,
                msgs, raw_chars, title, title_src, cwd, start_ts, end_ts, prompts_json, asst_json)
             VALUES (?1,'antigravity:a','a','antigravity',1,1,1,'','','',1,1,'[]','[]')",
            [path.to_str().unwrap()],
        ).unwrap();
        let missing = [WorkspaceRecord {
            session_id: "antigravity:a".into(),
            title: String::new(),
            original_cwd: String::new(),
            cwd: String::new(),
            bound: false,
            general: false,
            can_undo: false,
            available: true,
        }];
        let hint = collect(&db, &missing)
            .unwrap()
            .remove("antigravity:a")
            .unwrap()
            .hint();
        assert_eq!(hint.status, "unavailable");
        assert!(hint.directories.is_empty());
        assert!(hint.candidate.is_none());
    }

    #[test]
    fn offline_and_empty_sources_do_not_silently_agree() {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::open(&temp.path().join("kb")).unwrap();
        let one = temp.path().join("thread_history_1.sqlite");
        let two = temp.path().join("thread_history_2.sqlite");
        for path in [&one, &two] {
            db.conn.execute(
                "INSERT INTO source_records(source_path, canonical_id, native_id, agent, source_priority,
                    msgs, raw_chars, title, title_src, cwd, start_ts, end_ts, prompts_json, asst_json)
                 VALUES (?1,'codex:a','a','codex',1,1,1,'','','',1,1,'[]','[]')",
                [path.to_str().unwrap()],
            ).unwrap();
        }
        let missing = [WorkspaceRecord {
            session_id: "codex:a".into(),
            title: String::new(),
            original_cwd: String::new(),
            cwd: String::new(),
            bound: false,
            general: false,
            can_undo: false,
            available: true,
        }];
        let hint = || {
            collect(&db, &missing)
                .unwrap()
                .remove("codex:a")
                .unwrap()
                .hint()
        };
        let cmd =
            r#"INSERT INTO thread_items VALUES ('a','commandExecution','{"cwd":"/work/demo"}')"#;
        history_db(&one).execute_batch(cmd).unwrap();
        assert_eq!(hint().status, "unavailable");
        assert!(!two.exists());
        let second = history_db(&two);
        assert_eq!(hint().status, "unavailable");
        second.execute_batch(cmd).unwrap();
        let agreed = hint();
        assert_eq!(agreed.candidate.as_deref(), Some("/work/demo"));
        assert_eq!(agreed.observations, 2);
        assert_eq!(agreed.directories[0].observations, 2);
        second
            .execute_batch(r#"UPDATE thread_items SET item_json='{"cwd":"/work/other"}'"#)
            .unwrap();
        assert_eq!(hint().status, "conflict");
    }
}
