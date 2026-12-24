//! Only explicitly selected web exports. Never extract members to disk.
use super::{
    parse_chatgpt_conv, parse_claude_web_conv, RawSession, MAX_JSONL_BYTES, MAX_JSON_BYTES,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::Path;
use zip::{unstable::read::ZipIterable, ZipArchive};

const MAX_ENTRIES: usize = 16_384;

pub(crate) fn parse(path: &Path, agent: &str) -> Result<Vec<RawSession>> {
    parse_with(path, agent, |_| {})
}

/// Pass the complete conversation JSON (including ignored tool/metadata fields)
/// to the privacy scanner from the same bytes used for parsing.
pub(crate) fn parse_with(
    path: &Path,
    agent: &str,
    inspect: impl FnMut(&str),
) -> Result<Vec<RawSession>> {
    read_export(path, agent, inspect).map_err(|error| {
        // ZIP diagnostics may quote an attachment name. Never propagate one
        // through the CLI or a build warning, even in the error chain.
        if error.is::<zip::result::ZipError>() || error.is::<std::io::Error>() {
            anyhow!("invalid or unreadable ZIP export")
        } else {
            error
        }
    })
}

fn read_export(path: &Path, agent: &str, mut inspect: impl FnMut(&str)) -> Result<Vec<RawSession>> {
    ensure!(
        matches!(agent, "chatgpt" | "claude_web"),
        "unsupported ZIP source"
    );
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_JSONL_BYTES,
        "invalid or oversized ZIP source"
    );
    let mut input = BufReader::new(File::open(path)?);
    let count = ZipIterable::try_new(&mut input, Default::default())?.len();
    ensure!(count <= MAX_ENTRIES, "too many ZIP entries");
    let mut archive = ZipArchive::new(input)?;
    ensure!(archive.len() == count, "inconsistent ZIP entry count");
    archive
        .validate_header_consistency()
        .context("invalid ZIP headers")?;

    // Either conversations.json or a contiguous sequence of numbered parts,
    // all from one export directory. Do not guess between multiple exports.
    let mut folder = None;
    let mut parts = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index_data(index)?;
        let name = entry.name()?;
        let (dir, file) = name.rsplit_once('/').unwrap_or(("", &name));
        let number = if file == "conversations.json" {
            None
        } else if let Some(tail) = file.strip_prefix("conversations-") {
            let Some(digits) = tail.strip_suffix(".json") else {
                // Ignore unrelated attachments such as conversations-index.txt.
                continue;
            };
            ensure!(
                digits.bytes().all(|b| b.is_ascii_digit()),
                "invalid ZIP part number"
            );
            Some(digits.parse::<usize>()?)
        } else {
            continue;
        };
        ensure!(
            entry.is_file()
                && entry.enclosed_name().is_some()
                && !name.contains(['\\', ':'])
                && !name.split('/').any(|s| matches!(s, "" | "." | "..")),
            "unsafe ZIP conversation member"
        );
        ensure!(
            folder.get_or_insert_with(|| dir.to_owned()) == dir,
            "mixed ZIP export directories"
        );
        parts.push((number, index));
    }
    ensure!(
        !parts.is_empty(),
        "missing conversations.json or numbered parts"
    );
    parts.sort_unstable();
    let first = parts[0].0;
    match first {
        None => ensure!(parts.len() == 1, "mixed single and split ZIP export"),
        Some(start) => ensure!(
            start <= 1
                && parts
                    .iter()
                    .enumerate()
                    .all(|(n, p)| p.0 == Some(n + start)),
            "duplicate or missing ZIP conversation part"
        ),
    }

    let mut sessions = Vec::new();
    let mut ids = HashSet::new();
    let mut remaining = MAX_JSONL_BYTES;
    for (_, index) in parts {
        let member = archive.by_index(index)?;
        let size = member.size();
        ensure!(
            size <= MAX_JSON_BYTES.min(remaining),
            "oversized ZIP conversation data"
        );
        let mut raw = String::new();
        let n = member.take(size + 1).read_to_string(&mut raw)?;
        ensure!(n as u64 == size, "inconsistent ZIP conversation size");
        remaining -= size;
        let document: Value =
            serde_json::from_str(&raw).map_err(|_| anyhow!("invalid ZIP conversation JSON"))?;
        inspect(&raw);
        if raw.contains(r"\u") {
            inspect(&document.to_string());
        }
        let conversations = match &document {
            Value::Array(items) => items.as_slice(),
            Value::Object(_) => std::slice::from_ref(&document),
            _ => bail!("expected ZIP conversation object or array"),
        };
        for conv in conversations {
            let (id, session) = if agent == "chatgpt" {
                ensure!(conv["mapping"].is_object(), "expected ChatGPT conversation");
                (
                    conv.get("id").or_else(|| conv.get("conversation_id")),
                    parse_chatgpt_conv(conv, path),
                )
            } else {
                ensure!(
                    conv["chat_messages"].is_array(),
                    "expected Claude Web conversation"
                );
                (conv.get("uuid"), parse_claude_web_conv(conv, path))
            };
            // Plain exports allow a path-derived fallback. That would collide
            // across conversations in an archive, so require native identities.
            let id = id
                .and_then(Value::as_str)
                .context("missing ZIP conversation ID")?;
            ensure!(
                !id.trim().is_empty() && ids.insert(id.to_owned()),
                "blank or duplicate ZIP conversation ID"
            );
            if let Some(session) = session {
                sessions.push(session);
            }
        }
    }
    Ok(sessions)
}
