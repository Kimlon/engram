use super::{
    clean_text, is_boilerplate, make_session, open_sqlite_readonly_busy, update_range,
    value_ref_to_f64, value_ref_to_string, ParseOutcome, MAX_SQLITE_BYTES,
};
use crate::model::{RawSession, Turn};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

/// Codex may keep earlier generations next to the current state database.
pub(super) fn state_files(history: &Path) -> Result<Vec<PathBuf>> {
    let parent = history
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut files = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(version) = name
            .to_str()
            .and_then(|s| s.strip_prefix("state_"))
            .and_then(|s| s.strip_suffix(".sqlite"))
            .and_then(|s| s.parse::<u32>().ok())
        {
            files.push((version, entry.path()));
        }
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    Ok(files.into_iter().map(|(_, path)| path).collect())
}

pub fn codex_state_available(history: &Path) -> bool {
    state_files(history).is_ok_and(|paths| !paths.is_empty())
}

#[derive(Default)]
struct ThreadInfo {
    title: String,
    cwd: String,
    subagent: bool,
}

fn codex_catalog(history: &Path) -> Result<HashMap<String, ThreadInfo>> {
    let mut map = HashMap::new();
    let catalog = history.with_file_name("sqlite").join("codex.db");
    if catalog.try_exists()? {
        let db = open_sqlite_readonly_busy(&catalog)?;
        // The optional desktop title catalog is absent in some client versions.
        if let Ok(mut stmt) =
            db.prepare("SELECT thread_id, display_title, cwd FROM local_thread_catalog")
        {
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let Some(id) = value_ref_to_string(row.get_ref(0)?) else {
                    continue;
                };
                map.insert(
                    id,
                    ThreadInfo {
                        title: value_ref_to_string(row.get_ref(1)?).unwrap_or_default(),
                        cwd: value_ref_to_string(row.get_ref(2)?).unwrap_or_default(),
                        subagent: false,
                    },
                );
            }
        };
    }

    // Missing state is valid for older clients. An unreadable state or an unfamiliar
    // schema must not turn a previously excluded thread into a searchable session.
    for path in state_files(history)? {
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX_SQLITE_BYTES,
            "invalid Codex state file or size"
        );
        let db = open_sqlite_readonly_busy(&path)?;
        let mut stmt = db
            .prepare("SELECT id, cwd, source FROM threads")
            .with_context(|| {
                format!("cannot read Codex thread metadata from {}", path.display())
            })?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, String>(0)?;
            let info = map.entry(id).or_default();
            if info.cwd.trim().is_empty() {
                info.cwd = row.get::<_, Option<String>>(1)?.unwrap_or_default();
            }
            let source = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            let source = source.trim();
            if source.starts_with('{') {
                let origin: Value =
                    serde_json::from_str(source).context("invalid Codex thread source")?;
                info.subagent |= matches!(
                    origin.get("subagent"),
                    Some(Value::Object(_) | Value::String(_) | Value::Bool(true))
                );
            } else {
                info.subagent |= source == "subagent";
            }
        }
    }
    Ok(map)
}

fn text_part(block: &Value) -> Option<&str> {
    if let Some(text) = block.as_str() {
        return Some(text);
    }
    if block["thought"] == true
        || block["role"]
            .as_str()
            .is_some_and(|r| !matches!(r, "user" | "assistant"))
        || !matches!(
            block["type"].as_str(),
            None | Some("text" | "input_text" | "output_text" | "inputText" | "outputText")
        )
    {
        return None;
    }
    block["text"].as_str()
}

fn message_text(item: &Value, kind: &str, unsupported: &mut usize) -> String {
    let role = if kind == "userMessage" {
        "user"
    } else {
        "assistant"
    };
    if item["type"]
        .as_str()
        .is_some_and(|t| t != kind && t != "message")
        || item["role"].as_str().is_some_and(|r| r != role)
        || item["thought"] == true
        || super::internal_phase(item["phase"].as_str())
    {
        return String::new();
    }
    if kind == "agentMessage" {
        if let Some(text) = item["text"].as_str().filter(|s| !s.trim().is_empty()) {
            return clean_text(text);
        }
        if !item["text"].is_string() && item["content"].is_null() {
            *unsupported += 1;
            return String::new();
        }
    }
    let content = &item["content"];
    match content {
        Value::Array(blocks) => clean_text(
            &blocks
                .iter()
                .filter_map(text_part)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => clean_text(text_part(content).unwrap_or_default()),
    }
}

pub(super) fn parse(path: &Path) -> Result<ParseOutcome> {
    let catalog = codex_catalog(path)?;
    let con = open_sqlite_readonly_busy(path)?;
    let mut stmt = con
        .prepare(
            "SELECT thread_id, item_type, created_at_ms, item_json FROM thread_items \
             WHERE item_type IN ('userMessage', 'agentMessage') \
             ORDER BY thread_id, rollout_ordinal",
        )
        .with_context(|| format!("failed preparing thread_items query on {}", path.display()))?;

    #[derive(Default)]
    struct Acc {
        prompts: Vec<String>,
        asst: Vec<String>,
        start: Option<f64>,
        end: Option<f64>,
        timeline: Vec<Turn>,
        unsupported: usize,
    }

    let mut acc: BTreeMap<String, Acc> = BTreeMap::new();
    let mut excluded = BTreeSet::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let tid = row.get_ref(0)?.as_str()?;
        if catalog.get(tid).is_some_and(|info| info.subagent) {
            // A state file can be shared by multiple histories. Only exclude IDs
            // actually represented by the source being parsed.
            excluded.insert(tid.to_owned());
            continue;
        }
        let kind = row.get_ref(1)?.as_str()?;
        let item: Value = serde_json::from_str(row.get_ref(3)?.as_str()?)
            .context("invalid Codex history message")?;
        let entry = acc.entry(tid.to_owned()).or_default();
        let text = message_text(&item, kind, &mut entry.unsupported);
        if text.is_empty() || is_boilerplate(&text) {
            continue;
        }
        let ts = value_ref_to_f64(row.get_ref(2)?);
        update_range(&mut entry.start, &mut entry.end, ts);
        if kind == "userMessage" {
            entry.timeline.push(Turn::prompt(entry.prompts.len(), ts));
            entry.prompts.push(text);
        } else {
            entry
                .timeline
                .push(Turn::assistant(entry.asst.len(), ts).with_phase(item["phase"].as_str()));
            entry.asst.push(text);
        }
    }

    let mut sessions = Vec::new();
    for (tid, a) in acc {
        // Reading agentMessage.text also exposes internal assistant-only threads.
        if a.prompts.is_empty() {
            continue;
        }
        let info = catalog.get(&tid);
        if let Some(mut rec) = make_session(
            path,
            "codex",
            tid,
            info.map(|x| x.title.clone()).unwrap_or_default(),
            info.map(|x| x.cwd.clone()).unwrap_or_default(),
            a.prompts,
            a.asst,
            a.start,
            a.end,
            a.timeline.len(),
            10,
        ) {
            rec.bytes = 0;
            rec.unsupported_messages = a.unsupported;
            sessions.push(rec.with_timeline(a.timeline));
        }
    }
    let excluded: Vec<_> = excluded
        .into_iter()
        .map(|id| format!("codex:{id}"))
        .collect();
    Ok(match (sessions.is_empty(), excluded.is_empty()) {
        (false, false) => ParseOutcome::Mixed(sessions, excluded),
        (false, true) => ParseOutcome::Sessions(sessions),
        (true, false) => ParseOutcome::Excluded(excluded),
        (true, true) => ParseOutcome::Empty,
    })
}

pub fn parse_codex_db(path: &Path) -> Result<Vec<RawSession>> {
    Ok(match parse(path)? {
        ParseOutcome::Sessions(sessions) | ParseOutcome::Mixed(sessions, _) => sessions,
        ParseOutcome::Excluded(_) | ParseOutcome::Empty => Vec::new(),
    })
}
