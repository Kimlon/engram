use crate::adapters::{self, DiscoveredSource, ParseOutcome, ParsedSource};
use crate::config::{Config, INDEX_RULES_VERSION};
use crate::db::{
    clip_str, CachedClusterTerms, CachedFileMeta, Database, DirtyFileUpdate, FileSignatures,
    SchemaState, SessionTagUpdate, SessionUpsertEntry, SourceRecordRow, StoredSession,
};
use crate::extract::{
    clean_text, est_tokens, extract_artifacts, extract_turn_conclusions, message_stats,
};
use crate::model::{
    BuildSummary, CleanSession, EntityGraph, GateState, GraphEdge, JsonlCursor, LintIssue,
    LintReport, RawSession, Role, TopicPageMeta,
};

type WinnerResolution = (Vec<SessionUpsertEntry>, Vec<String>);
use crate::redact::{line_may_contain_secret_context, Redactor, REDACT_RULES_VERSION};
use crate::tokenizer::Tokenizer;
use anyhow::{bail, Context, Result};
use chrono::{Local, TimeZone};
use rayon::prelude::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

mod scan;

const GENERATOR: &str = concat!("engram/", env!("CARGO_PKG_VERSION"));
const MAX_SECRET_SCAN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_WIKI_TABLE_ROWS: usize = 200;

static SLUG_BAD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[\\/:*?"<>|\s]+"#).unwrap());
static MULTI_DASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-{2,}").unwrap());

static WINDOWS_RESERVED_NAMES: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

#[derive(Debug, Clone, Default)]
pub struct BuildOptions {
    pub force: bool,
    pub quiet: bool,
    pub allow_prune: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ManagedManifest {
    raw_files: Vec<String>,
    wiki_files: Vec<String>,
    #[serde(default)]
    pending_cleanup: Vec<String>,
}

/// Exclusive writer lock on `<kb>/_system/build.lock` with finite retry timeout + diagnostic PID.
pub struct KbLockGuard {
    _file: File,
}

/// Shared reader lock on `<kb>/_system/build.lock` so `recall` / `lint` / `mcp` never race with
/// staging DB promotion (`fs::rename` + `-wal`/`-shm` cleanup).
pub struct KbReadLock {
    _file: Option<File>,
}

impl KbLockGuard {
    pub(crate) fn acquire(kb_root: &Path) -> Result<Self> {
        let sys_dir = kb_root.join("_system");
        fs::create_dir_all(&sys_dir)?;
        check_in_place_target(kb_root, "_system/build.lock")?;
        let lock_path = sys_dir.join("build.lock");
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("failed to open KB lock {}", lock_path.display()))?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(_) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    let holder = fs::read_to_string(&lock_path).unwrap_or_default();
                    bail!(
                        "timed out acquiring exclusive KB lock {} (holder: {}): {e}",
                        lock_path.display(),
                        holder.trim()
                    );
                }
            }
        }
        let _ = file.set_len(0);
        let _ = writeln!(file, "pid={}", std::process::id());
        let _ = file.flush();
        Ok(Self { _file: file })
    }
}

impl KbReadLock {
    pub(crate) fn is_held(&self) -> bool {
        self._file.is_some()
    }

    pub fn acquire(kb_root: &Path) -> Result<Self> {
        // Even a reader may create a missing lock on a writable archive.
        check_in_place_target(kb_root, "_system/build.lock")?;
        let lock_path = kb_root.join("_system").join("build.lock");
        // On read-only media or before any build has created build.lock, proceed unlocked gracefully.
        let file = match OpenOptions::new().read(true).open(&lock_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Try creating if writable; ignore errors on read-only media.
                match OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&lock_path)
                {
                    Ok(f) => f,
                    Err(_) => return Ok(Self { _file: None }),
                }
            }
            Err(_) => return Ok(Self { _file: None }),
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match file.try_lock_shared() {
                Ok(()) => return Ok(Self { _file: Some(file) }),
                Err(_) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    bail!(
                        "timed out acquiring shared KB read lock {}: {e}",
                        lock_path.display()
                    );
                }
            }
        }
    }
}

fn atomic_write_impl(path: &Path, content: &str, sync: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let fname = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{fname}.engram-tmp.{}", std::process::id()));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Never truncate a leftover file in place. It may have another hard link.
    let mut file = match options.open(&tmp) {
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&tmp)?.is_file() =>
        {
            fs::remove_file(&tmp)?;
            options.open(&tmp)?
        }
        other => other?,
    };
    let result = (|| -> std::io::Result<()> {
        file.write_all(content.as_bytes())?;
        if sync {
            file.sync_all()?;
        }
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(result?)
}

/// Fast atomic write (temp + rename) for regenerable markdown snapshots/wiki pages.
fn atomic_write(path: &Path, content: &str) -> Result<()> {
    atomic_write_impl(path, content, false)
}

// Bound reads of existing files by the size of the newly rendered page.
// An oversized or unreadable file is never considered a match.
fn read_snapshot<'a>(path: &Path, len: usize, buffer: &'a mut Vec<u8>) -> Option<&'a [u8]> {
    let mut file = File::open(path).ok()?.take(len as u64 + 1);
    buffer.clear();
    buffer.reserve(len + 1);
    (file.read_to_end(buffer).ok()? == len).then_some(buffer.as_slice())
}

fn update_snapshot(root: &Path, rel: &str, content: &str) -> Result<()> {
    check_promotion_target(root, rel)?;
    let path = root.join(rel);
    if read_snapshot(&path, content.len(), &mut Vec::new()) == Some(content.as_bytes()) {
        return Ok(());
    }
    atomic_write(&path, content)
}

fn atomic_write_if_normalized_changed(
    path: &Path,
    content: &str,
    normalize: fn(&str) -> String,
) -> Result<()> {
    if let Ok(existing) = fs::read_to_string(path) {
        if normalize(&existing) == normalize(content) {
            return Ok(());
        }
    }
    atomic_write(path, content)
}

fn normalize_wiki_for_diff(md: &str) -> String {
    let mut out = String::with_capacity(md.len());
    let mut in_changelog = false;
    for line in md.lines() {
        if line.trim() == "## 更新日志" {
            in_changelog = true;
            out.push_str(line);
        } else if in_changelog && line.starts_with("- ") {
            if let Some(idx) = line.find(" 由 `") {
                out.push_str("- <ts>");
                out.push_str(&line[idx..]);
            } else {
                out.push_str(line);
            }
            in_changelog = false;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn normalize_index_for_diff(md: &str) -> String {
    let mut out = String::with_capacity(md.len());
    for line in md.lines() {
        if line.starts_with("> 生成时间：") {
            if let Some(idx) = line.find(" ｜ ") {
                out.push_str("> 生成时间：<ts>");
                out.push_str(&line[idx..]);
            } else {
                out.push_str(line);
            }
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

// Graph key order and the creation time are not content. Check existing
// node counts before serializing the (often large) list of edges.
fn graph_unchanged(json: &str, graph: &EntityGraph) -> Result<bool> {
    let Ok(serde_json::Value::Object(mut old)) = serde_json::from_str(json) else {
        return Ok(false);
    };
    old.remove("built_at");
    let Some(serde_json::Value::Object(nodes)) = old.remove("nodes") else {
        return Ok(false);
    };
    Ok(old.len() == 1
        && nodes.len() == graph.nodes.len()
        && graph.nodes.iter().all(|(name, &count)| {
            nodes.get(name).and_then(serde_json::Value::as_u64) == Some(count as u64)
        })
        && old.get("edges") == Some(&serde_json::to_value(&graph.edges)?))
}

/// Durable fsync'd atomic write for critical state/metadata files (`manifest.json`, `gate.json`, `build.intent`).
pub fn atomic_write_durable(path: &Path, content: &str) -> Result<()> {
    atomic_write_impl(path, content, true)
}

struct StagingDirGuard {
    dir: Option<PathBuf>,
}

impl StagingDirGuard {
    fn new(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    fn disarm(&mut self) {
        self.dir = None;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if let Some(ref d) = self.dir {
            let _ = fs::remove_dir_all(d);
        }
    }
}

/// Check each component without following links. A missing directory can be created at promotion.
fn check_promotion_target(kb_root: &Path, rel: &str) -> Result<()> {
    inspect_promotion_target(kb_root, rel).map(|_| ())
}

// Unlike files replaced by rename, a lock, database or journal may be
// modified through its existing inode. Never do that to a shared file.
fn check_in_place_target(kb_root: &Path, rel: &str) -> Result<()> {
    if inspect_promotion_target(kb_root, rel)? == Destination::Shared {
        bail!("refusing in-place changes to hard-linked file: {rel}");
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum Destination {
    Missing,
    Unique,
    Shared,
}

/// A file shared with a previous generation must be replaced even if the
/// bytes match. Use the metadata already read while checking each component.
fn inspect_promotion_target(kb_root: &Path, rel: &str) -> Result<Destination> {
    let mut path = kb_root.to_path_buf();
    let mut parts = Path::new(rel).components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            bail!("invalid staging destination: {rel}");
        };
        path.push(name);
        match fs::symlink_metadata(&path) {
            Ok(m) if parts.peek().is_some() && m.is_dir() => {}
            Ok(m) if parts.peek().is_none() && m.is_file() => {
                #[cfg(unix)]
                if std::os::unix::fs::MetadataExt::nlink(&m) != 1 {
                    return Ok(Destination::Shared);
                }
                return Ok(Destination::Unique);
            }
            Ok(_) => bail!("unexpected staging destination type: {}", path.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", path.display())),
        }
    }
    Ok(Destination::Missing)
}

// A month which disappears from the new manifest is never visited by
// publication. Check its parents too before unlinking an obsolete path.
fn remove_managed_file(root: &Path, rel: &str) -> Result<()> {
    check_promotion_target(root, rel)?;
    match fs::remove_file(root.join(rel)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

// A directory entry supplies both the name and the type without following
// links. Recheck the exact set at publication before moving a whole month.
fn complete_month(directory: &Path, files: &[impl AsRef<str>]) -> Result<bool> {
    if !directory.symlink_metadata()?.is_dir() {
        return Ok(false);
    }
    let mut expected: HashSet<_> = files
        .iter()
        .filter_map(|s| Path::new(s.as_ref()).file_name())
        .collect();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !expected.remove(entry.file_name().as_os_str()) || !entry.file_type()?.is_file() {
            return Ok(false);
        }
    }
    Ok(expected.is_empty())
}

fn check_staged_files(root: &Path, stage: &Path, staged_files: &[&str]) -> Result<()> {
    let mut individual = Vec::new();
    for group in staged_files.chunk_by(|a, b| Path::new(a).parent() == Path::new(b).parent()) {
        if group.len() >= 32 {
            let parent = Path::new(group[0])
                .parent()
                .context("invalid staged path")?;
            if parent.parent() == Some(Path::new("raw"))
                && root
                    .join(parent)
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                // All siblings have the same missing parent at the destination.
                // Check both chains once, then every individual source entry.
                check_promotion_target(root, group[0])?;
                check_promotion_target(stage, group[0])?;
                if complete_month(&stage.join(parent), group)? {
                    continue;
                }
            }
        }
        individual.extend_from_slice(group);
    }
    let checks: Vec<_> = individual
        .par_iter()
        .map(|rel| -> Result<()> {
            if !fs::symlink_metadata(stage.join(rel))?.is_file() {
                bail!("expected a regular staged file: {rel}");
            }
            check_promotion_target(root, rel)
        })
        .collect();
    for result in checks {
        result?;
    }
    Ok(())
}

/// Publish a new snapshot month with one rename. Never replace an existing
/// directory, or import anything other than the files checked in preflight.
/// An existing month (including any unmanaged files) keeps per-file updates.
fn publish_staged_files(kb: &Path, stage: &Path, files: &[&str]) -> Result<()> {
    for group in files.chunk_by(|a, b| Path::new(a).parent() == Path::new(b).parent()) {
        let parent = Path::new(group[0])
            .parent()
            .context("invalid staged path")?;
        let dst_dir = kb.join(parent);
        if group.len() > 1
            && parent.parent() == Some(Path::new("raw"))
            && dst_dir
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            let src_dir = stage.join(parent);
            if complete_month(&src_dir, group)? && fs::rename(&src_dir, &dst_dir).is_ok() {
                continue;
            }
        }
        fs::create_dir_all(&dst_dir)?;
        let publish = |rel: &&str| -> Result<()> {
            let dst = kb.join(rel);
            fs::rename(stage.join(rel), &dst)
                .with_context(|| format!("failed to publish {}", dst.display()))?;
            Ok(())
        };
        // Only disjoint, preflighted snapshots may move concurrently.
        // Join each month before the wiki, database and manifest can move.
        if group.len() >= 64 && parent.parent() == Some(Path::new("raw")) {
            group
                .par_chunks(group.len().div_ceil(4))
                .try_for_each(|chunk| chunk.iter().try_for_each(publish))?;
        } else {
            group.iter().try_for_each(publish)?;
        }
    }
    Ok(())
}

// Only kept for the lifetime of the writer lock. A rebuild still renders
// every page with the new redaction context. Do not put a second copy of an
// identical page in staging or change its inode at publication.
type RetainedSnapshots = HashMap<String, (usize, [u8; 32])>;

fn stage_snapshots(
    root: &Path,
    updates: &[SessionUpsertEntry],
    redactor: &Redactor,
    published: Option<&Path>,
) -> Result<RetainedSnapshots> {
    // This is the private staging tree. Never write directly to the live
    // snapshot or overwrite a colliding staged path.
    let mut parents = HashSet::new();
    let mut destinations = HashSet::new();
    for (_, rel, _) in updates {
        // Retained pages do not go through create_new's collision check.
        if published.is_some() && !destinations.insert(rel) {
            bail!("duplicate staged snapshot: {rel}");
        }
        let parent = Path::new(rel).parent().context("invalid raw path")?;
        if parents.insert(parent) {
            fs::create_dir_all(root.join(parent))?;
        }
    }
    drop(destinations);
    // Bound filesystem contention with the concurrent SQLite writer.
    let workers = if published.is_some() { 6 } else { 3 };
    updates
        .par_chunks(updates.len().div_ceil(workers).max(1))
        .map(|batch| -> Result<RetainedSnapshots> {
            let mut retained = HashMap::new();
            let mut buffer = Vec::new();
            for (clean, rel, _) in batch {
                let raw = render_raw_snapshot(clean, redactor);
                if let Some(kb) = published {
                    if inspect_promotion_target(kb, rel)? == Destination::Unique
                        && read_snapshot(&kb.join(rel), raw.len(), &mut buffer)
                            == Some(raw.as_bytes())
                    {
                        retained.insert(
                            rel.clone(),
                            (raw.len(), Sha256::digest(raw.as_bytes()).into()),
                        );
                        continue;
                    }
                }
                File::create_new(root.join(rel))?.write_all(raw.as_bytes())?;
            }
            Ok(retained)
        })
        .try_reduce(HashMap::new, |mut a, b| {
            a.extend(b);
            Ok(a)
        })
}

// Detect missing files, changed bytes and links introduced while the private
// SQLite database was being written. Fail before replacing even the backup.
fn check_retained_snapshots(root: &Path, retained: &RetainedSnapshots) -> Result<()> {
    // Keep the number of competing readers bounded even on large machines.
    let entries: Vec<_> = retained.iter().collect();
    entries
        .par_chunks(entries.len().div_ceil(6).max(1))
        .try_for_each(|batch| {
            let mut buffer = Vec::new();
            for &(rel, &(size, digest)) in batch {
                let page = if inspect_promotion_target(root, rel)? == Destination::Unique {
                    read_snapshot(&root.join(rel), size, &mut buffer)
                } else {
                    None
                };
                if !page.is_some_and(|bytes| <[u8; 32]>::from(Sha256::digest(bytes)) == digest) {
                    bail!("snapshot changed during rebuild: {rel}");
                }
            }
            Ok(())
        })
}

// Both tasks are read-only with respect to the live generation. The backup
// stays in private staging until every retained page has passed inspection.
fn prepare_backup(
    root: &Path,
    retained: &RetainedSnapshots,
    live_db_path: &Path,
    staged_backup: &Path,
    live_had_legacy_secret_cache: bool,
) -> Result<bool> {
    let copy = || -> Result<bool> {
        // Include committed WAL pages. Keep the source read-only without query_only,
        // which would also block SQLite from writing the new snapshot.
        rusqlite::Connection::open_with_flags(
            live_db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?
        .execute(
            "VACUUM INTO ?1",
            [staged_backup.to_str().context("invalid backup path")?],
        )
        .context("failed to back up live archive")?;
        let scrubbed = Database::scrub_legacy_secret_cache_at_path(staged_backup)
            .context("failed to scrub legacy secret cache from backup")?;
        if live_had_legacy_secret_cache && !scrubbed {
            bail!("legacy secret cache was not scrubbed from backup");
        }
        Ok(scrubbed)
    };
    if retained.is_empty() {
        return copy();
    }
    let (checked, backup) = rayon::join(|| check_retained_snapshots(root, retained), copy);
    checked?;
    backup
}

fn write_snapshots(
    root: &Path,
    to_upsert: &[SessionUpsertEntry],
    redactor: &Redactor,
) -> Result<()> {
    // Reuse the normal staging area. The next build cleans it under the
    // writer lock even if this process exits before its Drop guard runs.
    // Never leave a second, untracked copy under the published raw tree.
    let raw = root.join("raw");
    let stage = root.join("_system/staging");
    if to_upsert.len() >= 64
        && raw.symlink_metadata().is_ok_and(|m| m.is_dir())
        && raw
            .read_dir()
            .is_ok_and(|mut entries| entries.next().is_none())
        && fs::create_dir(&stage).is_ok()
    {
        let _guard = StagingDirGuard::new(stage.clone());
        stage_snapshots(&stage, to_upsert, redactor, None)?;
        let mut files: Vec<_> = to_upsert.iter().map(|(_, rel, _)| rel.as_str()).collect();
        files.sort_unstable();
        check_staged_files(root, &stage, &files)?;
        match publish_staged_files(root, &stage, &files) {
            // A separately mounted raw tree needs local temporary files.
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::CrossesDevices) => {}
            result => return result,
        }
    }
    // Large live batches share the same build intent and transaction
    // barrier. Keep per-file atomic replacement and unchanged-file checks.
    if to_upsert.len() >= 64 {
        let mut destinations = HashSet::with_capacity(to_upsert.len());
        if to_upsert.iter().all(|(_, rel, _)| destinations.insert(rel)) {
            return to_upsert
                .par_chunks(to_upsert.len().div_ceil(8))
                .try_for_each(|batch| {
                    for (clean, rel, _) in batch {
                        let page = render_raw_snapshot(clean, redactor);
                        update_snapshot(root, rel, &page)?;
                    }
                    Ok(())
                });
        }
    }
    // Preserve write order for overlapping destinations.
    for batch in to_upsert.chunks(32) {
        let render = |(clean, _, _): &SessionUpsertEntry| render_raw_snapshot(clean, redactor);
        let pages: Vec<_> = if batch.len() < 4 {
            batch.iter().map(render).collect()
        } else {
            batch.par_iter().map(render).collect()
        };
        for ((_, rel, _), page) in batch.iter().zip(pages) {
            update_snapshot(root, rel, &page)?;
        }
    }
    Ok(())
}

/// Reject any manifest path that attempts traversal (`..`), absolute paths, or escapes `raw/` / `wiki/`.
fn is_safe_manifest_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') {
        return false;
    }
    if !(rel.starts_with("raw/") || rel.starts_with("wiki/")) {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return false,
        }
    }
    true
}

// A complete month proves existence for all of its regular files with one
// directory scan. Extra entries, links, unreadable directories and unusual
// manifest paths must retain the per-path semantics of the repair check.
fn missing_raw_snapshots(root: &Path, files: &[String]) -> bool {
    fn parent(path: &str) -> Option<&str> {
        path.rsplit_once('/').map(|(dir, _)| dir)
    }
    let missing = |s: &String| is_safe_manifest_rel_path(s) && !root.join(s).exists();
    if files.len() < 128 {
        return files.iter().any(missing);
    }
    files
        .par_chunk_by(|a, b| parent(a) == parent(b))
        .any(|group| {
            if group.len() >= 32 {
                if let Some(dir) = parent(&group[0]) {
                    if Path::new(dir).parent() == Some(Path::new("raw"))
                        && group.iter().all(|s| {
                            let file = &s[dir.len() + 1..];
                            !matches!(file, "" | "." | "..")
                                && !file.contains('\\')
                                && is_safe_manifest_rel_path(s)
                        })
                        && group
                            .iter()
                            .max_by_key(|s| s.len())
                            .is_some_and(|s| root.join(s).is_file())
                        && complete_month(&root.join(dir), group).unwrap_or(false)
                    {
                        return false;
                    }
                }
            }
            group.par_iter().with_min_len(32).any(missing)
        })
}

fn load_manifest(kb_root: &Path) -> (ManagedManifest, bool) {
    let p = kb_root.join("_system").join("manifest.json");
    if !p.exists() {
        return (
            ManagedManifest::default(),
            kb_root.join("_system/engram.db").is_file(),
        );
    }
    match fs::read_to_string(&p) {
        Ok(s) => match serde_json::from_str::<ManagedManifest>(&s) {
            Ok(m) => (m, false),
            Err(_) => (ManagedManifest::default(), true),
        },
        Err(_) => (ManagedManifest::default(), true),
    }
}

fn save_manifest(kb_root: &Path, manifest: &ManagedManifest) -> Result<()> {
    let p = kb_root.join("_system").join("manifest.json");
    atomic_write_durable(&p, &serde_json::to_string_pretty(manifest)?)
}

fn is_engram_tmp_file(name: &str) -> bool {
    name.starts_with('.')
        && name
            .rsplit_once(".engram-tmp.")
            .is_some_and(|(_, pid)| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

fn cleanup_stale_tmp_files(dir: &Path) {
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if is_engram_tmp_file(name) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

fn remove_staging_files(staging_db_path: &Path) -> Result<()> {
    let candidates = [
        staging_db_path.to_path_buf(),
        PathBuf::from(format!("{}-wal", staging_db_path.display())),
        PathBuf::from(format!("{}-shm", staging_db_path.display())),
        PathBuf::from(format!("{}-journal", staging_db_path.display())),
    ];
    for p in candidates {
        if p.exists() {
            fs::remove_file(&p).with_context(|| {
                format!("failed removing leftover staging file {}", p.display())
            })?;
        }
    }
    Ok(())
}

/// Hash-based safe filename for `raw/` snapshots — prevents collisions across `/`, `-`,
/// case-insensitive macOS/Windows volumes, 48-char truncation, and Windows reserved device names (`CON`).
pub fn raw_snapshot_rel_path(canonical_id: &str, end_ts: f64) -> String {
    let ym = format_ym(end_ts);
    let mut h = Sha256::new();
    h.update(canonical_id.as_bytes());
    let hex = hex::encode(h.finalize());
    format!("raw/{ym}/s-{}.md", &hex[..16])
}

fn unescape_json_escapes(line: &str) -> String {
    // Equivalent to replacing backslash-quote, backslash-n, backslash-t
    // and finally paired backslashes, in that order (not a JSON decoder).
    // For N backslashes before an escape, one is consumed before pairing.
    let mut rest = line;
    let mut out = String::with_capacity(line.len());
    while let Some(i) = memchr::memchr(b'\\', rest.as_bytes()) {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let n = tail.as_bytes().iter().take_while(|&&b| b == b'\\').count();
        rest = &tail[n..];
        let escape = match rest.as_bytes().first() {
            Some(b'n') => '\n',
            Some(b't') => '\t',
            Some(b'"') => '"',
            _ => {
                out.push_str(&tail[..n.div_ceil(2)]);
                continue;
            }
        };
        out.push_str(&tail[..n / 2]);
        out.push(escape);
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

fn collect_line(slice: &[u8], r: &mut Redactor) {
    collect_input(slice, &String::from_utf8_lossy(slice), r);
}

fn collect_input(bytes: &[u8], line: &str, r: &mut Redactor) {
    let context = collect_text(line, r);
    let Some(first) = memchr::memchr(b'\\', bytes) else {
        return;
    };
    // Unicode and slash escapes can hide even the context marker. Preserve
    // key/value pairs and also check actual decoded strings: serializing a
    // string again would re-escape CRLF and other control characters.
    let encoded = memchr::memchr_iter(b'\\', &bytes[first..])
        .any(|i| matches!(bytes.get(first + i + 1), Some(b'u' | b'/')));
    if context || encoded {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
            if encoded {
                collect_text(&value.to_string(), r);
            }
            collect_json_strings(&value, r);
        }
    }
}

fn collect_json_strings(value: &serde_json::Value, r: &mut Redactor) {
    match value {
        serde_json::Value::String(s) => r.collect(s),
        serde_json::Value::Object(fields) => {
            for field in fields.values() {
                collect_json_strings(field, r);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_strings(item, r);
            }
        }
        _ => {}
    }
}

fn collect_text(line: &str, r: &mut Redactor) -> bool {
    if !line_may_contain_secret_context(line) {
        return false;
    }
    r.collect(line);
    if line.contains('\\') {
        r.collect(&unescape_json_escapes(line));
    }
    true
}

/// Lossy, bounded-line secret scanner: rejects non-regular files (FIFO/device/symlink), enforces
/// size cap, and uses `read_until(b'\n')` + `from_utf8_lossy` so a single invalid UTF-8 byte NEVER
/// aborts secret collection for the rest of the file!
enum ScannedInput {
    Snapshot(scan::Log),
    Collected(ParseOutcome),
    Rollout(Result<ParsedSource>),
}

fn scan_file_for_secrets(
    path: &Path,
    r: &mut Redactor,
    snapshot: bool,
    plan: Option<&scan::Plan>,
    fresh_rollout: bool,
) -> Result<Option<ScannedInput>> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "refusing to secret-scan non-regular file {}",
            path.display()
        );
    }
    let (file_limit, line_limit) = if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
    {
        (adapters::MAX_JSONL_BYTES, adapters::MAX_JSONL_LINE_BYTES)
    } else {
        // Single-line documents may exceed the JSONL line cap, but must
        // still obey the same byte limit as the parser after discovery.
        let limit = if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json") || e.eq_ignore_ascii_case("md"))
        {
            adapters::MAX_JSON_BYTES
        } else {
            MAX_SECRET_SCAN_BYTES
        };
        (limit, limit as usize)
    };
    if meta.len() > file_limit {
        bail!(
            "file exceeds secret-scan size limit ({} > {} bytes)",
            meta.len(),
            file_limit
        );
    }
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    // A live log can grow throughout a build. Only publish the same bytes
    // that went through this scan and leave later appends to the next refresh.
    if snapshot {
        // Short, new, uncompressed Codex logs have no old cursor or replay
        // plan. Observe every raw line before event filtering. Keep decoded
        // field collection in its original global phase, before sanitizing.
        if fresh_rollout && meta.len() < scan::MIN_BYTES && plan.is_none() {
            let mut scanned = 0u64;
            let parsed = adapters::parse_new_rollout(path, file, meta.len(), &mut |bytes, line| {
                scanned += bytes.len() as u64;
                collect_input(bytes, line, r);
            });
            if scanned != meta.len() {
                if let Err(error) = parsed {
                    if error.is::<std::io::Error>() {
                        return Err(error);
                    }
                }
                bail!("source shortened during secret scan");
            }
            return Ok(Some(ScannedInput::Rollout(parsed)));
        }
        return scan::read(file, meta.len(), r, plan)
            .map(ScannedInput::Snapshot)
            .map(Some);
    }
    adapters::read_bounded_lines(file, file_limit, line_limit, |slice| collect_line(slice, r))?;
    Ok(None)
}

fn sanitize_record(raw: &RawSession, path_str: &str, redactor: &Redactor) -> SourceRecordRow {
    let canonical_id = format!("{}:{}", raw.agent, raw.id);
    let title = redactor.redact(&clean_text(&raw.title));
    let cwd = redactor.redact(&raw.cwd);
    let cleaned = |messages: &[String]| {
        let mut kept = Vec::with_capacity(messages.len());
        let positions = messages
            .iter()
            .map(|message| {
                let value = redactor.redact(&clean_text(message));
                if value.is_empty() {
                    return None;
                }
                kept.push(value);
                Some(kept.len() - 1)
            })
            .collect::<Vec<_>>();
        (kept, positions)
    };
    let (prompts, p_index) = cleaned(&raw.prompts);
    let (asst, a_index) = cleaned(&raw.asst);
    let timeline = raw
        .timeline
        .iter()
        .copied()
        .filter_map(|mut turn| {
            let positions = match turn.role {
                Role::Prompt => &p_index,
                Role::Assistant => &a_index,
            };
            turn.index = positions.get(turn.index).copied().flatten()?;
            Some(turn)
        })
        .collect();
    let raw_chars = prompts.iter().map(|s| s.chars().count()).sum::<usize>()
        + asst.iter().map(|s| s.chars().count()).sum::<usize>();
    SourceRecordRow {
        source_path: path_str.to_owned(),
        canonical_id,
        native_id: raw.id.clone(),
        agent: raw.agent.clone(),
        source_priority: raw.source_priority,
        msgs: raw.msgs,
        raw_chars,
        title,
        title_src: raw.title_src.clone(),
        cwd,
        start: raw.start,
        end: raw.end,
        prompts,
        asst,
        timeline,
        truncated_messages: raw.truncated_messages,
        unsupported_messages: raw.unsupported_messages,
    }
}

struct SanitizedSource {
    rows: Vec<SourceRecordRow>,
    excluded_ids: Vec<String>,
    cursor: Option<JsonlCursor>,
    reused: u64,
    empty: bool,
}

fn sanitize_source(
    source: ParsedSource,
    path: &str,
    agent: &str,
    redactor: &Redactor,
) -> SanitizedSource {
    // An explicit exclusion must not be mistaken for a failed empty parse.
    let empty = matches!(source.outcome, ParseOutcome::Empty);
    let (batch, excluded_ids) = match source.outcome {
        ParseOutcome::Empty => (Vec::new(), Vec::new()),
        ParseOutcome::Excluded(ids) => (Vec::new(), ids),
        ParseOutcome::Sessions(batch) => (batch, Vec::new()),
        ParseOutcome::Mixed(batch, ids) => (batch, ids),
    };
    let clean = |raw: &RawSession| sanitize_record(raw, path, redactor);
    let rows: Vec<_> = if batch.len() <= 1 {
        batch.iter().map(clean).collect()
    } else {
        batch.par_iter().map(clean).collect()
    };
    // A resumable Claude prefix must be lossless. Never replay a
    // sanitized title or turn as if it were the original parser state.
    let cursor = source.cursor.filter(|_| {
        agent != "claude"
            || matches!((batch.as_slice(), rows.as_slice()),
            ([raw], [row]) if raw.title == row.title && raw.cwd == row.cwd
                && raw.prompts == row.prompts && raw.asst == row.asst)
    });
    SanitizedSource {
        rows,
        excluded_ids,
        cursor,
        reused: source.reused,
        empty,
    }
}

fn collect_decoded(redactor: &mut Redactor, outcome: &ParseOutcome) {
    if let ParseOutcome::Sessions(batch) | ParseOutcome::Mixed(batch, _) = outcome {
        for raw in batch {
            redactor.collect(&raw.title);
            redactor.collect(&raw.cwd);
            for message in raw.prompts.iter().chain(&raw.asst) {
                redactor.collect(message);
            }
        }
    }
}

struct SecretScanOutput {
    reused: u64,
    // Each input points into cache_entries, which owns its exact path.
    inputs: Vec<(usize, ScannedInput)>,
    redactor: Redactor,
    // Transient evidence, indexed by cache entry, never written to disk.
    raw_contexts: HashMap<usize, Redactor>,
    cache_entries: Vec<(String, String, bool)>,
    failed_paths: HashSet<String>,
    incomplete_context: bool,
    warnings: Vec<String>,
}

// This is a scanner cache key, separate from the public source signature
// and redaction rules. A line replay is only sufficient if it covers
// every value the adapter found, including values split across blocks.
// Never trust an older writer's clean flag or sanitized checkpoint here.
const SCAN_REVISION: &str = "j3:";
const DECODE_REQUIRED: &str = "d3:";

fn collect_cached_fields(
    path: &Path,
    agent: &str,
    input: Option<&ScannedInput>,
    raw: &mut Redactor,
) -> Result<bool> {
    let outcome = if let Some(ScannedInput::Snapshot(log)) = input {
        let snapshot = Some(&log.cursor);
        if agent == "claude" {
            adapters::parse_claude_log(path, None, snapshot, &mut false)?.outcome
        } else {
            adapters::parse_codex_log(path, None, snapshot)?.outcome
        }
    } else {
        adapters::iter_sessions_with_outcome(path, Some(agent))?
    };
    let mut decoded = Redactor::new();
    collect_decoded(&mut decoded, &outcome);
    let needs_decode = !raw.covers(&decoded);
    raw.merge_from(&decoded);
    Ok(needs_decode)
}

/// Incremental Rayon parallel secret-context scan: skips unchanged CLEAN files using `file_secret_cache`
/// (`has_secrets` flag only — zero plaintext cached!) and re-scans any previously secret-bearing or
/// dirty file in memory so global cross-file redaction stays complete.
fn collect_global_redactor_incremental(
    all_files: &[(String, PathBuf, String)],
    dirty_files: &[(String, PathBuf, String)],
    secret_cache: &HashMap<String, (String, bool)>,
    unavailable_secret_paths: &[String],
    force_rescan: bool,
    new_archive: bool,
    plans: &mut scan::Plans,
) -> SecretScanOutput {
    // A first build usually scans exactly the dirty list. Confirm this before
    // avoiding the temporary path set; keep Path equality for mixed updates.
    let all_dirty = all_files.len() == dirty_files.len()
        && all_files
            .iter()
            .zip(dirty_files)
            .all(|(a, b)| a.1.as_os_str() == b.1.as_os_str());
    let dirty: HashSet<&Path> = if all_dirty {
        HashSet::new()
    } else {
        dirty_files.iter().map(|(_, p, _)| p.as_path()).collect()
    };
    let is_dirty = |path: &Path| all_dirty || dirty.contains(path);
    let mut global = Redactor::new();
    let mut to_scan: Vec<&(String, PathBuf, String)> = Vec::new();
    for item in all_files {
        if !force_rescan
            && !secret_cache.is_empty()
            && !(is_dirty(item.1.as_path())
                && ((item.0 == "codex" && adapters::compressed_rollout(&item.1))
                    || adapters::export_archive(&item.1, &item.0)))
        {
            if let Some((cached_sig, has_secrets)) =
                secret_cache.get(item.1.to_string_lossy().as_ref())
            {
                if !*has_secrets && cached_sig.strip_prefix(SCAN_REVISION) == Some(item.2.as_str())
                {
                    continue;
                }
            }
        }
        to_scan.push(item);
    }

    let partials: Vec<_> = to_scan
        .par_iter()
        .map(|(agent, path, dep_sig)| {
            let p_str = path.to_string_lossy().to_string();
            let mut r = Redactor::new();
            let mut errs = Vec::new();
            let mut scanned = None;
            let mut decoded = false;
            if path.is_dir() {
                for entry_res in WalkDir::new(path).max_depth(6) {
                    match entry_res {
                        Ok(e) if e.file_type().is_file() => {
                            if let Err(err) =
                                scan_file_for_secrets(e.path(), &mut r, false, None, false)
                            {
                                errs.push(format!(
                                    "secret-scan failed ({}): {err}",
                                    e.path().display()
                                ));
                            }
                        }
                        Ok(_) => {}
                        Err(err) => errs.push(format!(
                            "secret-scan walk failed ({}): {err}",
                            path.display()
                        )),
                    }
                }
            } else {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if agent == "codex" && adapters::compressed_rollout(path) {
                    decoded = true;
                    match adapters::parse_rollout(path, None, None, |line, text| {
                        collect_input(line, text, &mut r);
                    }) {
                        Ok(parsed) => {
                            // Merge decoded context even when only the secret cache
                            // needs refreshing. Retain a snapshot only for dirty rows.
                            collect_decoded(&mut r, &parsed.outcome);
                            if is_dirty(path.as_path()) {
                                scanned = Some(ScannedInput::Collected(parsed.outcome));
                            }
                        }
                        Err(err) => errs.push(format!(
                            "secret-scan zst failed ({}): {err}",
                            path.display()
                        )),
                    }
                } else if agent == "dsh"
                    || matches!(ext.as_str(), "sqlite" | "db" | "zstd")
                    || adapters::export_archive(path, agent)
                {
                    // Keep the exact snapshot we scanned, including any exclusions.
                    decoded = true;
                    let result = if adapters::export_archive(path, agent) {
                        adapters::export_zip::parse_with(path, agent, |text| {
                            collect_line(text.as_bytes(), &mut r)
                        })
                        .map(|rows| {
                            if rows.is_empty() {
                                ParseOutcome::Empty
                            } else {
                                ParseOutcome::Sessions(rows)
                            }
                        })
                    } else {
                        adapters::iter_sessions_with_outcome(path, Some(agent.as_str()))
                    };
                    match result {
                        Ok(outcome) => {
                            collect_decoded(&mut r, &outcome);
                            if is_dirty(path.as_path()) {
                                scanned = Some(ScannedInput::Collected(outcome));
                            }
                        }
                        Err(err) => errs.push(format!(
                            "secret-scan {ext} failed ({}): {err}",
                            path.display()
                        )),
                    }
                } else {
                    match scan_file_for_secrets(
                        path,
                        &mut r,
                        matches!(agent.as_str(), "codex" | "claude") && ext == "jsonl",
                        plans.get(&p_str),
                        new_archive && agent == "codex" && is_dirty(path.as_path()),
                    ) {
                        Ok(s) => scanned = s,
                        Err(err) => {
                            errs.push(format!("secret-scan failed ({}): {err}", path.display()))
                        }
                    }
                }
            }
            let mut revision = SCAN_REVISION;
            let needs_fields = if is_dirty(path) {
                // An append may resume from already sanitized messages. If
                // the old writer did not prove line coverage, collect from
                // the original bounded snapshot before using that prefix.
                matches!(scanned, Some(ScannedInput::Snapshot(_)))
                    && secret_cache
                        .get(&p_str)
                        .is_some_and(|(sig, _)| !sig.starts_with(SCAN_REVISION))
            } else {
                // No dirty-row parse follows for an unchanged source.
                !secret_cache.get(&p_str).is_some_and(|(sig, _)| {
                    sig.strip_prefix(SCAN_REVISION) == Some(dep_sig.as_str())
                })
            };
            if !decoded && errs.is_empty() && needs_fields {
                match collect_cached_fields(path, agent, scanned.as_ref(), &mut r) {
                    Ok(true) => revision = DECODE_REQUIRED,
                    Ok(false) => {}
                    Err(err) => {
                        revision = DECODE_REQUIRED;
                        errs.push(format!(
                            "secret-scan decode failed ({}): {err}",
                            path.display()
                        ));
                    }
                }
            }
            (p_str, format!("{revision}{dep_sig}"), r, errs, scanned)
        })
        .collect();

    let mut reused = 0;
    let mut inputs = Vec::with_capacity(partials.iter().filter(|row| row.4.is_some()).count());
    let mut new_cache_entries = Vec::with_capacity(partials.len());
    let mut raw_contexts = HashMap::new();
    let mut failed_paths = HashSet::new();
    let mut warnings = Vec::new();
    let mut incomplete_context = false;
    for p in unavailable_secret_paths {
        incomplete_context = true;
        warnings.push(format!(
            "secret-scan context incomplete: previously secret-bearing source unavailable (preserving existing archive): {p}"
        ));
    }
    for (p_str, dep_sig, r, errs, scanned) in partials {
        if errs.is_empty() {
            if let Some(mut input) = scanned {
                if let ScannedInput::Snapshot(log) = &mut input {
                    reused += log.reused;
                    plans.update(&p_str, log.plan.take());
                }
                inputs.push((new_cache_entries.len(), input));
            }
            let has_secrets = r.has_secrets();
            global.merge_from(&r);
            if has_secrets && is_dirty(Path::new(&p_str)) {
                raw_contexts.insert(new_cache_entries.len(), r);
            }
            new_cache_entries.push((p_str, dep_sig, has_secrets));
        } else {
            if dep_sig.starts_with(DECODE_REQUIRED)
                || secret_cache
                    .get(&p_str)
                    .is_some_and(|(_, had_secrets)| *had_secrets)
            {
                incomplete_context = true;
            }
            // Merge whatever was collected before failure, but mark path failed (fail-closed!).
            global.merge_from(&r);
            failed_paths.insert(p_str);
            warnings.extend(errs);
        }
    }
    global.finalize();
    SecretScanOutput {
        reused,
        redactor: global,
        raw_contexts,
        inputs,
        cache_entries: new_cache_entries,
        failed_paths,
        incomplete_context,
        warnings,
    }
}

fn count_populated_files(
    cache: &HashMap<String, CachedFileMeta>,
    removed: &[String],
) -> (usize, usize) {
    let prev_populated = cache.values().filter(|m| !m.session_ids.is_empty()).count();
    let vanished_populated = removed
        .iter()
        .filter(|p| cache.get(*p).is_some_and(|m| !m.session_ids.is_empty()))
        .count();
    (prev_populated, vanished_populated)
}

fn check_deletion_circuit_breaker(
    prev_files: usize,
    vanished_files: usize,
    prev_sessions: usize,
    deleted_sessions: usize,
) -> Option<String> {
    if prev_sessions >= 2 && deleted_sessions >= prev_sessions {
        return Some(format!(
            "deletion circuit breaker tripped: {deleted_sessions} of {prev_sessions} sessions would be deleted (total wipe; pass --allow-prune to force cleanup)"
        ));
    }
    if prev_sessions >= 3 && deleted_sessions >= 2 && deleted_sessions * 100 > prev_sessions * 30 {
        return Some(format!(
            "deletion circuit breaker tripped: {deleted_sessions} of {prev_sessions} sessions would be deleted (>30%; pass --allow-prune to force cleanup)"
        ));
    }
    if prev_files >= 10 && vanished_files * 100 > prev_files * 30 {
        return Some(format!(
            "deletion circuit breaker tripped: {vanished_files} of {prev_files} cached source files vanished (>30%; pass --allow-prune to force cleanup)"
        ));
    }
    None
}

/// Distinguish confirmed deletion / config removal from unmounted/unreadable roots or transient skips.
/// If the configured source root owning `cached_path` is itself missing or unreadable (e.g. unmounted
/// external volume or cloud drive), returns `false` so cached sessions are NEVER wiped!
fn is_confirmed_removed(cached_path: &str, active_roots: &[PathBuf]) -> bool {
    let p = Path::new(cached_path);
    let p_abs = crate::config::abs_path(p);

    // Find all configured roots that lexically or canonically contain `cached_path`.
    let matching_roots: Vec<&PathBuf> = active_roots
        .iter()
        .filter(|root| {
            let r_abs = crate::config::abs_path(root);
            if p_abs == r_abs || p_abs.starts_with(&r_abs) {
                return true;
            }
            if let (Ok(pc), Ok(rc)) = (fs::canonicalize(p), fs::canonicalize(root)) {
                return pc == rc || pc.starts_with(&rc);
            }
            false
        })
        .collect();

    // If the file is no longer under ANY configured root, the user removed that source -> confirmed removed.
    if matching_roots.is_empty() {
        return true;
    }

    // If ALL owning roots are currently missing or unreadable (unmounted drive / cloud eviction),
    // treat as temporarily unavailable -> preserve cached sessions!
    let any_root_accessible = matching_roots.iter().any(|root| {
        if root.is_dir() {
            fs::read_dir(root).is_ok()
        } else {
            fs::metadata(root).is_ok()
        }
    });
    if !any_root_accessible {
        return false;
    }

    // Owning root IS accessible: confirm deleted only if file itself genuinely returns NotFound.
    match fs::metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
        Ok(_) => false,
    }
}

fn ensure_redact_salt(db: &Database, kb_root: &Path) -> Result<String> {
    if let Some(s) = db.get_meta("redact_salt")? {
        if !s.is_empty() {
            return Ok(s);
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h = Sha256::new();
    h.update(kb_root.to_string_lossy().as_bytes());
    h.update(nanos.to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    let salt = hex::encode(h.finalize())[..16].to_string();
    db.set_meta("redact_salt", &salt)?;
    Ok(salt)
}

/// Lightweight read-only check whether configured sources have unindexed changes relative
/// to `_system/engram.db`, without initializing Jieba or parsing session files.
pub fn has_unindexed_changes(cfg: &Config, kb_root: &Path) -> Result<bool> {
    check_sources(cfg, kb_root, &mut SourceTimings::default())
}

#[derive(Default, Serialize)]
pub struct SourceTimings {
    discovery: u128,
    cache_read: u128,
    signatures: u128,
}

pub(crate) fn check_sources(
    cfg: &Config,
    kb_root: &Path,
    timings: &mut SourceTimings,
) -> Result<bool> {
    let lock = KbReadLock::acquire(kb_root)?;
    let large = lock.is_held()
        && kb_root
            .join("_system/engram.db")
            .metadata()
            .is_ok_and(|meta| meta.len() >= 2 * 1024 * 1024);
    let discover = || {
        let start = Instant::now();
        let paths = if large {
            cfg.unchecked_candidates()
        } else {
            cfg.discover_sources().sources
        };
        (paths, start.elapsed().as_micros())
    };
    let load = || {
        let start = Instant::now();
        let result = read_signatures(cfg, kb_root, Some(&lock));
        (result, start.elapsed().as_micros())
    };
    // Finish enumerating before checking the actual files. A normal
    // search need only stat each regular file once for both size and date.
    let ((discovery, discovery_us), (cache, cache_us)) = if large {
        rayon::join(discover, load)
    } else {
        (discover(), load())
    };
    timings.discovery = discovery_us;
    timings.cache_read = cache_us;
    let cache = cache?;
    if !large || cache.is_none() {
        return Ok(check_discovered(
            cfg,
            &discovery,
            cache.as_ref(),
            timings,
            false,
        ));
    }
    if !check_discovered(cfg, &discovery, cache.as_ref(), timings, true) {
        return Ok(false);
    }
    // Changes, uncertain types and irregular roots need the complete
    // discovery rules, including oversized files and alternate formats.
    let start = Instant::now();
    let full = cfg.discover_sources();
    timings.discovery += start.elapsed().as_micros();
    let probes = timings.signatures;
    let changed = check_discovered(cfg, &full.sources, cache.as_ref(), timings, false);
    timings.signatures += probes;
    Ok(changed)
}

/// The caller holds a read lock and may already have discovered the sources for status reporting.
pub fn has_changes_in_sources(
    cfg: &Config,
    kb_root: &Path,
    sources: &[DiscoveredSource],
) -> Result<bool> {
    Ok(check_discovered(
        cfg,
        sources,
        read_signatures(cfg, kb_root, None)?.as_ref(),
        &mut SourceTimings::default(),
        false,
    ))
}

fn read_signatures(
    cfg: &Config,
    kb_root: &Path,
    lock: Option<&KbReadLock>,
) -> Result<Option<FileSignatures>> {
    let db = match Database::current_reader(kb_root, lock) {
        Ok(db) => db,
        Err(SchemaState::Fresh) => return Ok(Some(Vec::new())),
        Err(_) => return Ok(None),
    };
    db.conn
        .execute_batch("PRAGMA busy_timeout = 5000; PRAGMA query_only = ON;")?;
    if kb_root.join("_system/build.intent").exists()
        || db.get_meta("build_in_progress")?.as_deref() == Some("1")
        || db.get_meta("pipeline_fingerprint")?.as_deref() != Some(&cfg.pipeline_fingerprint())
        || db.get_meta("tokenizer_fingerprint")?.as_deref() != Some(&cfg.tokenizer_fingerprint())
        || db.get_meta("redact_rules_version")?.as_deref() != Some(REDACT_RULES_VERSION)
    {
        return Ok(None);
    }
    Ok(Some(db.file_signatures()?))
}

fn check_discovered(
    cfg: &Config,
    sources: &[DiscoveredSource],
    cache: Option<&FileSignatures>,
    timings: &mut SourceTimings,
    probe: bool,
) -> bool {
    let Some(rows) = cache else {
        return true;
    };
    let start = Instant::now();
    // A new archive often stores rows in discovery order. Check every
    // native filename before taking this path. SQLite does not promise row
    // order, and overlapping roots or lossy paths need first-owner lookup.
    let aligned = sources
        .iter()
        .flat_map(|s| &s.files)
        .map(|p| p.as_os_str())
        .eq(rows.iter().map(|r| std::ffi::OsStr::new(&r.0)));
    let mut file_cache = HashMap::new();
    if !aligned {
        file_cache.extend(rows.iter().map(|r| (r.0.as_str(), Some(r))));
    }
    let mut remaining = rows.len();
    for src in sources {
        let pver = adapters::parser_version(&src.agent);
        let mut checks = Vec::with_capacity(src.files.len());
        for f in &src.files {
            let (_, agent, signature, version) = if aligned {
                &rows[rows.len() - remaining]
            } else {
                let key = f.to_string_lossy();
                if probe && f.to_str().is_none() {
                    timings.signatures = start.elapsed().as_micros();
                    return true;
                }
                let Some(slot) = file_cache.get_mut(key.as_ref()) else {
                    timings.signatures = start.elapsed().as_micros();
                    return true;
                };
                let Some(row) = slot.take() else {
                    // Two different caps can apply to overlapping roots.
                    // Resolve their first accepted owner by full discovery.
                    if probe {
                        timings.signatures = start.elapsed().as_micros();
                        return true;
                    }
                    continue;
                };
                row
            };
            if agent != &src.agent || *version != pver {
                timings.signatures = start.elapsed().as_micros();
                return true;
            }
            remaining -= 1;
            checks.push((f, signature.as_str()));
        }
        // A discovery list may be stale: always stat again, including symlinks
        // and companion files. Share the canonical parent only within a batch.
        let changed = |chunk: &[(&PathBuf, &str)]| {
            let mut batch = adapters::SignatureBatch::default();
            chunk.iter().any(|(f, expected)| {
                if probe {
                    !batch.current_file(f, &src.agent, expected)
                } else {
                    batch.signature(f, &src.agent) != *expected
                }
            })
        };
        let dirty = if checks.len() >= 128 {
            checks
                .par_chunks(checks.len().div_ceil(8).max(32))
                .any(changed)
        } else {
            changed(&checks)
        };
        if dirty {
            timings.signatures = start.elapsed().as_micros();
            return true;
        }
    }
    timings.signatures = start.elapsed().as_micros();
    // Every distinct discovered path was checked against the cache.
    if remaining == 0 {
        return false;
    }
    let active_roots = cfg.active_roots();
    for (cached_path, entry) in &file_cache {
        if entry.is_some() && is_confirmed_removed(cached_path, &active_roots) {
            return true;
        }
    }
    false
}

pub fn run_build(cfg: &Config, kb_root: &Path, opts: &BuildOptions) -> Result<BuildSummary> {
    // Serialize writers on this KB (and coordinate with shared readers/lint)
    let lock = KbLockGuard::acquire(kb_root)?;
    run_locked(cfg, kb_root, opts, &lock, None)
}

pub(crate) fn run_locked(
    cfg: &Config,
    kb_root: &Path,
    opts: &BuildOptions,
    _lock: &KbLockGuard,
    change: Option<(&crate::privacy::Policy, &HashSet<String>)>,
) -> Result<BuildSummary> {
    let t0 = Instant::now();
    let mut timings_ms = std::collections::BTreeMap::new();
    let mut previous_ms = 0;
    let mut finish_stage = |name: &str| {
        let elapsed = t0.elapsed().as_millis();
        timings_ms.insert(name.to_owned(), elapsed - previous_ms);
        previous_ms = elapsed;
    };
    // Both ordinary builds and privacy rebuilds reach this point under
    // the writer lock. Never clean or populate a redirected directory.
    for name in ["raw", "wiki"] {
        let dir = kb_root.join(name);
        fs::create_dir_all(&dir)?;
        anyhow::ensure!(
            dir.symlink_metadata()?.is_dir(),
            "expected a managed directory: {name}"
        );
    }
    for rel in [
        "_system/engram.db",
        "_system/engram.db-wal",
        "_system/engram.db-shm",
        "_system/engram.db-journal",
    ] {
        check_in_place_target(kb_root, rel)?;
    }
    cleanup_stale_tmp_files(&kb_root.join("_system"));
    cleanup_stale_tmp_files(&kb_root.join("wiki"));

    let intent_path = kb_root.join("_system").join("build.intent");
    let prev_intent_leftover = intent_path.exists();

    let (prev_manifest, manifest_corrupt) = load_manifest(kb_root);
    for rel in &prev_manifest.wiki_files {
        if rel.starts_with("wiki/") && is_safe_manifest_rel_path(rel) {
            check_promotion_target(kb_root, rel)?;
        }
    }
    let schema_state = Database::schema_state(kb_root);
    let needs_migration = matches!(
        schema_state,
        SchemaState::Outdated(_) | SchemaState::Corrupt(_)
    );
    let published = crate::privacy::Policy::load(kb_root)?;
    let policy = change.map_or(&published, |(rules, _)| rules);
    let repairing_privacy = prev_intent_leftover && kb_root.join(crate::privacy::FILE).is_file();
    if matches!(schema_state, SchemaState::Current) && !repairing_privacy {
        published.verify(&Database::open_readonly(kb_root)?)?;
    }
    let use_staging = opts.force || needs_migration || repairing_privacy;

    let live_db_path = kb_root.join("_system").join("engram.db");
    let legacy_staging_db_path = kb_root.join("_system").join("engram.db.staging");
    let staging_dir = kb_root.join("_system").join("staging");
    let staging_db_path = staging_dir.join("_system").join("engram.db");

    // Always clean leftover staging artifacts while holding the exclusive KB lock.
    remove_staging_files(&legacy_staging_db_path)?;
    if staging_dir.exists() {
        fs::remove_dir_all(&staging_dir).with_context(|| {
            format!(
                "failed removing leftover staging dir {}",
                staging_dir.display()
            )
        })?;
    }

    // Snapshot live DB inventory BEFORE opening staging so staging/migration builds enforce the
    // exact same offline-root & deletion circuit-breaker protections as incremental builds!
    let mut prev_live_file_cache: HashMap<String, CachedFileMeta> = HashMap::new();
    let mut prev_live_session_ids: HashSet<String> = HashSet::new();
    let mut prev_live_secret_cache: HashMap<String, (String, bool)> = HashMap::new();
    let mut live_had_legacy_secret_cache = false;
    if use_staging && live_db_path.exists() {
        if let Ok(live_ro) = Database::open_readonly(kb_root) {
            if let Ok(fc) = live_ro.load_file_cache() {
                prev_live_file_cache = fc;
            }
            if let Ok(cids) = live_ro.load_all_canonical_ids_in_sessions() {
                prev_live_session_ids.extend(cids);
            }
            if let Ok(sc) = live_ro.load_file_secret_cache() {
                prev_live_secret_cache = sc;
            }
            live_had_legacy_secret_cache =
                live_ro.has_legacy_plaintext_secret_cache().unwrap_or(false);
        }
    }

    let mut staging_guard = if use_staging {
        fs::create_dir_all(staging_dir.join("raw"))?;
        fs::create_dir_all(staging_dir.join("wiki"))?;
        fs::create_dir_all(staging_dir.join("_system"))?;
        Some(StagingDirGuard::new(staging_dir.clone()))
    } else {
        None
    };

    // For a new database the number of inputs can guide SQLite's initial
    // page size. Reuse this discovery and re-stat the files below as usual.
    let initial =
        (use_staging || matches!(schema_state, SchemaState::Fresh)).then(|| cfg.discover_sources());
    let input_files = initial
        .as_ref()
        .map_or(0, |d| d.sources.iter().map(|s| s.files.len()).sum());
    let db_path = if use_staging {
        &staging_db_path
    } else {
        &live_db_path
    };
    let mut db = Database::open_for_build(db_path, input_files)?;
    if use_staging {
        // This private database has one owner until checked close and
        // promotion. Write new pages directly instead of copying the entire
        // database through a WAL. Keep journaling and synchronous writes.
        db.conn
            .execute_batch("PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=DELETE;")?;
    }

    let prev_in_progress = !use_staging
        && db
            .get_meta("build_in_progress")?
            .map(|v| v == "1")
            .unwrap_or(false);
    let pipeline_fp = cfg.pipeline_fingerprint();
    let prev_pipeline_fp = if use_staging {
        String::new()
    } else {
        db.get_meta("pipeline_fingerprint")?.unwrap_or_default()
    };
    let prev_redact_fp = if use_staging {
        String::new()
    } else {
        db.get_meta("redact_fingerprint")?.unwrap_or_default()
    };
    let prev_redact_rules_ver = if use_staging {
        String::new()
    } else {
        db.get_meta("redact_rules_version")?.unwrap_or_default()
    };
    let redact_rules_changed = prev_redact_rules_ver != REDACT_RULES_VERSION;
    let gate_path = kb_root.join("_system").join("gate.json");
    let existing_gate: Option<GateState> = fs::read_to_string(&gate_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    // Under the exclusive writer lock these three checks are independent.
    // Preserve discovery errors first and re-stat sources before cache hits.
    let discover = || initial.unwrap_or_else(|| cfg.discover_sources());
    let missing_raw = || missing_raw_snapshots(kb_root, &prev_manifest.raw_files);
    let (discovery, cached, missing_managed_raw) = if use_staging {
        (discover(), Ok(HashMap::new()), false)
    } else if prev_manifest.raw_files.len() >= 128 {
        let reader = &mut db;
        let ((sources, cache), missing) = rayon::join(
            || rayon::join(discover, move || reader.load_file_cache()),
            missing_raw,
        );
        (sources, cache, missing)
    } else {
        (discover(), db.load_file_cache(), missing_raw())
    };
    let sources: Vec<DiscoveredSource> = discovery.sources;
    let mut warnings: Vec<String> = Vec::new();
    warnings.extend(discovery.unsupported_logs.warning());
    for sk in &discovery.skipped_files {
        warnings.push(format!(
            "skipped oversized {} source {} ({} bytes > {} bytes limit)",
            sk.agent,
            sk.path.display(),
            sk.size_bytes,
            sk.limit_bytes
        ));
    }
    if !discovery.explicit_roots_all_skipped.is_empty() {
        let skipped_desc: Vec<String> = discovery
            .skipped_files
            .iter()
            .filter(|s| s.explicit_source)
            .map(|s| {
                format!(
                    "{} ({} > {} bytes)",
                    s.path.display(),
                    s.size_bytes,
                    s.limit_bytes
                )
            })
            .collect();
        drop(db);
        bail!(
            "aborting build: explicit source(s) contained only oversized files exceeding size limits: {}",
            skipped_desc.join("; ")
        );
    }

    let active_roots = cfg.active_roots();

    let file_cache = cached?;

    // Build current discovered file inventory with high-precision companion dependency signatures
    let capacity = sources.iter().map(|s| s.files.len()).sum();
    let mut all_files = Vec::with_capacity(capacity);
    let mut current_path_set = HashSet::with_capacity(capacity);
    for src in &sources {
        let paths: Vec<_> = src
            .files
            .iter()
            .filter(|f| current_path_set.insert(f.to_string_lossy()))
            .collect();
        let inventory = |batch: &mut adapters::SignatureBatch, f: &&PathBuf| {
            (
                src.agent.clone(),
                (*f).clone(),
                batch.signature(f, &src.agent),
            )
        };
        if paths.len() >= 128 {
            // Deduplicate in source order before doing independent filesystem work.
            let entries: Vec<_> = paths
                .par_iter()
                .with_min_len(paths.len().div_ceil(8).max(32))
                .map_init(adapters::SignatureBatch::default, inventory)
                .collect();
            all_files.extend(entries);
        } else {
            let mut batch = adapters::SignatureBatch::default();
            all_files.extend(paths.iter().map(|f| inventory(&mut batch, f)));
        }
    }
    let files_total = all_files.len();

    // Determine CONFIRMED removed sources vs unmounted roots / unreadable files (for BOTH incremental and staging!)
    let mut removed_paths: Vec<String> = Vec::new();
    let mut unavailable_paths: Vec<String> = Vec::new();
    let inventory_cache = if use_staging {
        &prev_live_file_cache
    } else {
        &file_cache
    };
    // DSH upgrades retain older generations in the same session directory.
    // They are neither offline sources nor deleted conversations.
    let dsh_logs: HashMap<_, _> = all_files
        .iter()
        .filter(|(agent, path, _)| agent == "dsh" && adapters::dsh_generation(path).is_some())
        .map(|(_, path, _)| (path.parent(), path.to_string_lossy()))
        .collect();
    // A rollout may be packed or re-opened between builds. Do not retire
    // the old path until its sibling actually yielded the original session.
    let mut replacements = Vec::new();
    for (cached_path, meta) in inventory_cache {
        if !current_path_set.contains(cached_path.as_str()) {
            let old = Path::new(cached_path);
            if meta.agent == "dsh" && adapters::dsh_generation(old).is_some() {
                if let Some(new) = dsh_logs.get(&old.parent()) {
                    replacements.push((cached_path, new.as_ref()));
                    continue;
                }
            }
            if meta.agent == "codex" {
                let sibling = if adapters::compressed_rollout(old) {
                    Some(old.with_extension(""))
                } else if old.extension().is_some_and(|ext| ext == "jsonl") {
                    Some(old.with_extension("jsonl.zst"))
                } else {
                    None
                };
                if discovery.skipped_files.iter().any(|sk| {
                    sk.agent == "codex" && (sk.path == old || Some(&sk.path) == sibling.as_ref())
                }) {
                    bail!("oversized Codex replacement; archive preserved: {cached_path}");
                }
                if let Some(new) = sibling
                    .as_ref()
                    .and_then(|p| current_path_set.get(p.to_string_lossy().as_ref()))
                {
                    replacements.push((cached_path, new.as_ref()));
                    continue;
                }
            }
            if discovery.unsupported_logs.may_replace(old) && !opts.allow_prune {
                bail!(
                    "unsupported compressed replacement for {} source; archive preserved",
                    meta.agent
                );
            }
            if is_confirmed_removed(cached_path, &active_roots) {
                removed_paths.push(cached_path.clone());
            } else {
                unavailable_paths.push(cached_path.clone());
                warnings.push(format!(
                    "source temporarily unavailable or skipped (preserved cached sessions): {cached_path}"
                ));
            }
        }
    }
    removed_paths.sort();
    unavailable_paths.sort();

    let populated_unavailable: Vec<&String> = unavailable_paths
        .iter()
        .filter(|p| {
            inventory_cache
                .get(*p)
                .is_some_and(|m| !m.session_ids.is_empty())
        })
        .collect();
    if use_staging && !opts.allow_prune && !populated_unavailable.is_empty() {
        drop(db);
        bail!(
            "aborting full/migration build: {} cached source(s) with archived sessions temporarily unavailable (live archive preserved; reconnect sources or pass --allow-prune): {}",
            populated_unavailable.len(),
            populated_unavailable
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    // Reapplying rules to a masked cwd cannot restore its original value.
    // On an upgrade, reparse only affected sources under the new global
    // redactor. Offline sources keep their cached, sanitized records.
    let masked_workspaces = if redact_rules_changed && !use_staging && !file_cache.is_empty() {
        db.sources_with_masked_workspace()?
    } else {
        HashSet::new()
    };
    let mut dirty_files: Vec<(String, PathBuf, String)> = Vec::new();
    let mut files_skipped_cached = 0usize;
    for item in &all_files {
        if !use_staging {
            let path = item.1.to_string_lossy();
            if let Some(cached) = file_cache.get(path.as_ref()) {
                if cached.dep_sig == item.2
                    && cached.agent == item.0
                    && cached.parser_ver == adapters::parser_version(&item.0)
                    && !masked_workspaces.contains(path.as_ref())
                {
                    files_skipped_cached += 1;
                    continue;
                }
            }
        }
        dirty_files.push(item.clone());
    }

    let config_changed = prev_pipeline_fp != pipeline_fp;
    let tokenizer_fp = cfg.tokenizer_fingerprint();
    let index_changed = db.get_meta("tokenizer_fingerprint")?.as_deref() != Some(&tokenizer_fp);
    let existing_sessions_count = db.count_sessions()?;
    let missing_managed_wiki = !use_staging
        && prev_manifest
            .wiki_files
            .iter()
            .any(|w| is_safe_manifest_rel_path(w) && !kb_root.join(w).exists());
    let missing_index = !use_staging
        && (existing_sessions_count > 0 || !prev_manifest.wiki_files.is_empty())
        && !kb_root.join("index.md").exists();
    let needs_view_repair = missing_managed_wiki
        || missing_index
        || !kb_root.join("_system/graph.json").is_file()
        || existing_gate.is_none();
    let needs_repair = prev_in_progress
        || prev_intent_leftover
        || manifest_corrupt
        || !prev_manifest.pending_cleanup.is_empty()
        || missing_managed_raw
        || needs_view_repair;

    // Fast path: zero changes, config unchanged, gate/wiki/raw/index valid, previous build clean -> instant return!
    if !use_staging
        && dirty_files.is_empty()
        && removed_paths.is_empty()
        && replacements.is_empty()
        && !config_changed
        && !index_changed
        && !redact_rules_changed
        && !needs_repair
    {
        if let Some(gate) = existing_gate {
            crate::recall::refresh_inbox_spans(&db, std::iter::empty(), Vec::new())?;
            crate::recall::backfill_search_indexes(&db, existing_sessions_count)?;
            let topics = db.load_topics(true)?;
            let t_cnt = topics.iter().filter(|t| !t.is_archive).count();
            let a_cnt = topics.iter().filter(|t| t.is_archive).count();
            let g_edges: usize = db
                .conn
                .query_row("SELECT COUNT(*) FROM entity_edges", [], |r| r.get(0))
                .unwrap_or(0);
            let sessions_total = existing_sessions_count;
            finish_stage("inventory");
            return Ok(BuildSummary {
                elapsed_ms: t0.elapsed().as_millis(),
                timings_ms,
                sources_found: sources.len(),
                files_total,
                files_parsed: 0,
                files_appended: 0,
                jsonl_bytes_reused: 0,
                source_record_changes: 0,
                secret_scan_bytes_reused: 0,
                files_skipped_cached,
                files_failed: 0,
                sessions_total,
                sessions_upserted: 0,
                sessions_deleted: 0,
                topic_pages: t_cnt,
                archive_pages: a_cnt,
                graph_edges: g_edges,
                secrets_masked: 0,
                warnings,
                gate,
            });
        }
    }

    finish_stage("inventory");
    // Defer Jieba initialization until after the zero-change fast path returns!
    let tokenizer = Tokenizer::new(&cfg.domain_words, &cfg.synonyms);

    // View settings and query synonyms do not change the archived sessions or their FTS tokens.
    if !use_staging
        && dirty_files.is_empty()
        && removed_paths.is_empty()
        && replacements.is_empty()
        && !index_changed
        && !redact_rules_changed
        && !prev_in_progress
        && !prev_intent_leftover
        && !manifest_corrupt
        && prev_manifest.pending_cleanup.is_empty()
        && !missing_managed_raw
        && (needs_view_repair || config_changed)
    {
        let all_sessions = view_sessions(&db)?;
        crate::recall::refresh_inbox_spans(&db, std::iter::empty(), Vec::new())?;
        crate::recall::backfill_search_indexes(&db, existing_sessions_count)?;
        let empty_redactor = Redactor::new();
        atomic_write_durable(&intent_path, &format!("pid={}\n", std::process::id()))?;
        db.set_meta("build_in_progress", "1")?;
        let (topic_pages_count, archive_pages_count, graph_edges_count, gate, new_wiki_files) =
            rebuild_wiki_and_graph(
                cfg,
                kb_root,
                &kb_root.join("wiki"),
                true,
                &mut db,
                &all_sessions,
                &tokenizer,
                &empty_redactor,
                &prev_manifest.wiki_files,
                manifest_corrupt,
                None,
            )?;
        save_manifest(
            kb_root,
            &ManagedManifest {
                raw_files: prev_manifest.raw_files.clone(),
                wiki_files: new_wiki_files,
                pending_cleanup: prev_manifest.pending_cleanup.clone(),
            },
        )?;
        db.set_meta("pipeline_fingerprint", &pipeline_fp)?;
        db.set_meta("build_in_progress", "0")?;
        let _ = fs::remove_file(&intent_path);
        finish_stage("views");
        let summary = BuildSummary {
            elapsed_ms: t0.elapsed().as_millis(),
            timings_ms,
            sources_found: sources.len(),
            files_total,
            files_parsed: 0,
            files_appended: 0,
            jsonl_bytes_reused: 0,
            source_record_changes: 0,
            secret_scan_bytes_reused: 0,
            files_skipped_cached,
            files_failed: 0,
            sessions_total: all_sessions.len(),
            sessions_upserted: 0,
            sessions_deleted: 0,
            topic_pages: topic_pages_count,
            archive_pages: archive_pages_count,
            graph_edges: graph_edges_count,
            secrets_masked: 0,
            warnings,
            gate,
        };
        atomic_write_durable(
            &kb_root.join("_system").join("last_build.json"),
            &serde_json::to_string_pretty(&summary)?,
        )?;
        return Ok(summary);
    }

    let redact_salt = ensure_redact_salt(&db, kb_root)?;

    // Step A: Build incremental global redaction context FIRST (fail-closed: never parse/write files
    // when secret scan failed or a previously secret-bearing source is unavailable!).
    // A rules change forces every readable source through the new scanner.
    // Keep older positive flags for offline and failed-source safeguards.
    let secret_cache = if use_staging {
        HashMap::new()
    } else {
        db.load_file_secret_cache().unwrap_or_default()
    };
    let secret_inventory_for_unavail = if use_staging {
        &prev_live_secret_cache
    } else {
        &secret_cache
    };
    let unavailable_secret_paths: Vec<String> = unavailable_paths
        .iter()
        .filter(|p| {
            secret_inventory_for_unavail
                .get(*p)
                .is_some_and(|(_, has_secrets)| *has_secrets)
        })
        .cloned()
        .collect();
    let mut plans = if use_staging || redact_rules_changed {
        scan::Plans::default()
    } else {
        scan::Plans::load(&db)?
    };
    finish_stage("setup");
    let scan_out = collect_global_redactor_incremental(
        &all_files,
        &dirty_files,
        &secret_cache,
        &unavailable_secret_paths,
        use_staging || redact_rules_changed,
        use_staging || matches!(schema_state, SchemaState::Fresh),
        &mut plans,
    );
    finish_stage("scan");
    let mut redactor = scan_out.redactor;
    let mut new_secret_cache_entries = scan_out.cache_entries;
    let scan_failed_paths = scan_out.failed_paths;
    warnings.extend(scan_out.warnings);

    let dirty_count = dirty_files.len();
    let preserve_archive = |timings_ms, warnings, secrets_masked| {
        let topics = db.load_topics(true).unwrap_or_default();
        let t_cnt = topics.iter().filter(|t| !t.is_archive).count();
        let a_cnt = topics.iter().filter(|t| t.is_archive).count();
        let g_edges: usize = db
            .conn
            .query_row("SELECT COUNT(*) FROM entity_edges", [], |r| r.get(0))
            .unwrap_or(0);
        let gate = existing_gate.clone().unwrap_or_else(|| {
            compute_gate(cfg, &db.load_all_sessions().unwrap_or_default(), &topics)
        });
        BuildSummary {
            elapsed_ms: t0.elapsed().as_millis(),
            timings_ms,
            sources_found: sources.len(),
            files_total,
            files_parsed: 0,
            files_appended: 0,
            jsonl_bytes_reused: 0,
            source_record_changes: 0,
            secret_scan_bytes_reused: 0,
            files_skipped_cached,
            files_failed: dirty_count,
            sessions_total: existing_sessions_count,
            sessions_upserted: 0,
            sessions_deleted: 0,
            topic_pages: t_cnt,
            archive_pages: a_cnt,
            graph_edges: g_edges,
            secrets_masked,
            warnings,
            gate,
        }
    };

    if scan_out.incomplete_context {
        if use_staging {
            drop(db);
            bail!(
                "aborting full/migration build: secret-scan context incomplete (live archive preserved): {}",
                warnings.join("; ")
            );
        } else if !dirty_files.is_empty()
            || !removed_paths.is_empty()
            || config_changed
            || redact_rules_changed
        {
            return Ok(preserve_archive(
                timings_ms,
                warnings,
                redactor.secret_count(),
            ));
        }
    }

    // Step B: Parse dirty files whose secret scan succeeded (fail-closed on scan failures!).
    let mut files_failed = 0usize;
    let parse_candidates: Vec<(String, PathBuf, String)> = dirty_files
        .into_iter()
        .filter(|(_, p, _)| {
            let ps = p.to_string_lossy();
            if scan_failed_paths.contains(ps.as_ref()) {
                files_failed += 1;
                warnings.push(format!(
                    "skipping parse for secret-scan-failed file (fail-closed): {ps}"
                ));
                false
            } else {
                true
            }
        })
        .collect();

    // Rayon preserved source order. Verify every path before consuming the
    // snapshots directly; sparse and mixed updates still use exact lookup.
    let mut inputs = scan_out.inputs.into_iter();
    let mut by_path = HashMap::new();
    if inputs.len() != parse_candidates.len()
        || !inputs
            .as_slice()
            .iter()
            .zip(&parse_candidates)
            .all(|((i, _), (_, path, _))| new_secret_cache_entries[*i].0 == path.to_string_lossy())
    {
        by_path.extend(
            inputs
                .by_ref()
                .map(|(i, input)| (new_secret_cache_entries[i].0.as_str(), input)),
        );
    }

    // Read SQLite on this thread before passing owned checkpoints to Rayon.
    let mut resumable = Vec::with_capacity(parse_candidates.len());
    for (agent, path, dep_sig) in parse_candidates {
        let key = path.to_string_lossy();
        let log = matches!(agent.as_str(), "codex" | "claude")
            && path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
        let cached = file_cache.get(key.as_ref());
        let checkpoint = if log
            && !use_staging
            && !redact_rules_changed
            && secret_cache.contains_key(key.as_ref())
            && cached.is_some_and(|m| {
                m.agent == agent
                    && m.parser_ver == adapters::parser_version(&agent)
                    && m.session_ids.len() == 1
            }) {
            db.jsonl_checkpoint(&key, &agent)?
        } else {
            None
        };
        let scanned = inputs
            .next()
            .map(|(_, input)| input)
            .or_else(|| by_path.remove(key.as_ref()));
        resumable.push((agent, path, dep_sig, log, checkpoint, scanned));
    }
    let parsed_results: Vec<_> = resumable
        .into_par_iter()
        .map(|(agent, path, dep_sig, log, checkpoint, scanned)| {
            let already_collected = matches!(scanned, Some(ScannedInput::Collected(_)));
            let was_excluding = adapters::is_codex_history(&path)
                && inventory_cache
                    .get(path.to_string_lossy().as_ref())
                    .is_some_and(|prev| !prev.excluded_ids.is_empty());
            let res = if was_excluding && !adapters::codex_state_available(&path) {
                Err(anyhow::anyhow!(
                    "Codex state unavailable; preserving prior exclusions and history"
                ))
            } else if let Some(ScannedInput::Collected(outcome)) = scanned {
                Ok(ParsedSource::from(outcome))
            } else if let Some(ScannedInput::Rollout(result)) = scanned {
                result
            } else if log {
                let snapshot = match &scanned {
                    Some(ScannedInput::Snapshot(log)) => Some(&log.cursor),
                    _ => None,
                };
                if agent == "claude" {
                    adapters::parse_claude_log(&path, checkpoint, snapshot, &mut false)
                } else {
                    adapters::parse_codex_log(&path, checkpoint, snapshot)
                }
            } else {
                adapters::iter_sessions_with_outcome(&path, Some(&agent)).map(ParsedSource::from)
            };
            (
                path.to_string_lossy().into_owned(),
                agent,
                dep_sig,
                already_collected,
                res,
            )
        })
        .collect();

    drop(inputs);
    drop(by_path);
    finish_stage("parse");
    // Also collect from decoded parsed fields (catches any escaped format missed by raw line scan).
    // Compare against this file's own raw evidence. A duplicate in a
    // different file cannot prove that this file will be safe to replay
    // after the other file is removed.
    let mut secret_cache_has_secrets_idx = None;
    // A log usually holds just one session. Scan decoded fields across files,
    // then merge in source order so duplicate secrets keep the same cache
    // attribution. Bound the lifetime of the per-file secret sets.
    for chunk in parsed_results.chunks(256) {
        let found: Vec<_> = chunk
            .par_iter()
            .map(|(_, _, _, already_collected, res)| {
                let mut local = Redactor::new();
                if !already_collected {
                    if let Ok(parsed) = res {
                        collect_decoded(&mut local, &parsed.outcome);
                    }
                }
                local
            })
            .collect();
        for ((path_str, _, dep_sig, _, parsed), local) in chunk.iter().zip(found) {
            // Keeping the old rows after an unreadable or truncated owner
            // also requires keeping the old context for its references.
            if !use_staging
                && (parsed.is_err()
                    || (!opts.allow_prune
                        && matches!(parsed, Ok(p) if matches!(p.outcome, ParseOutcome::Empty))))
                && secret_cache
                    .get(path_str)
                    .is_some_and(|(sig, positive)| *positive || !sig.starts_with(SCAN_REVISION))
                && file_cache
                    .get(path_str)
                    .is_some_and(|old| !old.session_ids.is_empty())
            {
                warnings.push(format!(
                    "secret-scan context incomplete: cannot decode previous source (preserving existing archive): {path_str}"
                ));
                return Ok(preserve_archive(
                    timings_ms,
                    warnings,
                    redactor.secret_count(),
                ));
            }
            if !local.has_secrets() {
                continue;
            }
            redactor.merge_from(&local);
            let by_path = secret_cache_has_secrets_idx.get_or_insert_with(|| {
                new_secret_cache_entries
                    .iter()
                    .enumerate()
                    .map(|(i, (path, _, _))| (path.clone(), i))
                    .collect::<HashMap<_, _>>()
            });
            if let Some(&idx) = by_path.get(path_str) {
                if !scan_out
                    .raw_contexts
                    .get(&idx)
                    .is_some_and(|raw| raw.covers(&local))
                {
                    new_secret_cache_entries[idx].1 = format!("{DECODE_REQUIRED}{dep_sig}");
                    new_secret_cache_entries[idx].2 = true;
                }
            } else {
                new_secret_cache_entries.push((
                    path_str.clone(),
                    format!("{DECODE_REQUIRED}{dep_sig}"),
                    true,
                ));
            }
        }
    }
    drop(secret_cache_has_secrets_idx);
    drop(scan_out.raw_contexts);
    redactor.finalize();
    let secrets_masked = redactor.secret_count();
    let redact_fp = redactor.context_fingerprint_with_salt(&redact_salt);
    let redact_changed = !use_staging
        && (redact_rules_changed
            || (prev_redact_fp.is_empty() && existing_sessions_count > 0)
            || (!prev_redact_fp.is_empty() && prev_redact_fp != redact_fp));

    finish_stage("collect");
    let mut files_parsed = 0usize;
    let mut files_appended = 0;
    let mut jsonl_bytes_reused = 0;
    let mut dirty_db_updates: Vec<DirtyFileUpdate> = Vec::new();
    let mut affected_canonicals: HashSet<String> = HashSet::new();

    // The global context must be final before sanitizing even the first
    // record. Consume the parsed messages here, keeping only clean rows.
    // Validation and diagnostics below still run in the original order.
    let prepared: Vec<_> = parsed_results
        .into_par_iter()
        .map(|(path, agent, sig, _, parsed)| {
            let result = parsed.map(|input| sanitize_source(input, &path, &agent, &redactor));
            (path, agent, sig, result)
        })
        .collect();
    for (path_str, agent, dep_sig, res) in prepared {
        let pver = adapters::parser_version(&agent);
        let SanitizedSource {
            rows,
            excluded_ids,
            cursor,
            reused,
            empty,
        } = match res {
            Ok(parsed) => parsed,
            Err(err) => {
                files_failed += 1;
                warnings.push(format!("parse failed ({path_str}): {err}"));
                continue;
            }
        };
        if empty
            && !use_staging
            && !opts.allow_prune
            && file_cache
                .get(&path_str)
                .is_some_and(|prev| !prev.session_ids.is_empty())
        {
            files_failed += 1;
            warnings.push(format!(
                "previously archived source parsed empty (preserving cached sessions; pass --allow-prune to delete): {path_str}"
            ));
            continue;
        }
        files_parsed += 1;
        if reused > 0 {
            files_appended += 1;
            jsonl_bytes_reused += reused;
        }
        affected_canonicals.extend(excluded_ids.iter().cloned());
        if adapters::export_archive(Path::new(&path_str), &agent) && !opts.allow_prune {
            if let Some(previous) = inventory_cache.get(&path_str) {
                let ids: HashSet<_> = rows.iter().map(|row| &row.canonical_id).collect();
                if previous.session_ids.iter().any(|id| !ids.contains(id)) {
                    bail!("ZIP export lost previously archived sessions; archive preserved");
                }
            }
        }
        if agent == "codex"
            && adapters::compressed_rollout(Path::new(&path_str))
            && !opts.allow_prune
        {
            if let Some(old) = inventory_cache.get(&path_str) {
                for id in old.session_ids.iter().chain(&old.excluded_ids) {
                    if !rows.iter().any(|row| row.canonical_id == *id) && !excluded_ids.contains(id)
                    {
                        bail!("Codex log changed session identity; archive preserved: {path_str}");
                    }
                }
            }
        }
        affected_canonicals.extend(rows.iter().map(|row| row.canonical_id.clone()));
        let truncated: usize = rows.iter().map(|r| r.truncated_messages).sum();
        let unsupported: usize = rows.iter().map(|r| r.unsupported_messages).sum();
        if truncated + unsupported > 0 {
            warnings.push(format!("{agent} source {path_str}: {truncated} truncated, {unsupported} unsupported message(s)"));
        }
        dirty_db_updates.push(DirtyFileUpdate {
            path: path_str,
            agent,
            dep_sig,
            parser_ver: pver,
            cursor,
            excluded_ids,
            rows,
        });
    }

    let hidden = policy.filter(
        kb_root,
        &db,
        &mut dirty_db_updates,
        change.map(|(_, ids)| ids),
    )?;
    if !use_staging && !hidden.ids.is_empty() {
        // A newly blocked copy may have counterparts in unchanged sources.
        // Stage a clean generation instead of leaving those rows or FTS pages.
        let previous = db.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM source_records WHERE canonical_id IN (SELECT value FROM json_each(?1)))",
            [serde_json::to_string(&hidden.ids)?],
            |r| r.get::<_, bool>(0),
        )?;
        if previous {
            drop(db);
            return run_locked(
                cfg,
                kb_root,
                &BuildOptions {
                    force: true,
                    ..opts.clone()
                },
                _lock,
                None,
            );
        }
    }
    let private_publish = change.is_some()
        || repairing_privacy
        || (use_staging && policy.active() && !prev_live_session_ids.is_disjoint(&hidden.ids));
    finish_stage("sanitize");
    // Never publish an incomplete archive on destructive `--force` or schema migration!
    if use_staging && files_failed > 0 {
        drop(db);
        bail!(
            "aborting full/migration build because {files_failed} source file(s) failed to scan/parse (live archive preserved): {}",
            warnings.join("; ")
        );
    }

    // Both deletion and replacement invalidate previous winners and exclusions.
    // Only accepted updates participate, so a failed parse retains the cached state.
    let deleted_count = removed_paths.len();
    if !replacements.is_empty() {
        let updates: HashMap<_, _> = dirty_db_updates
            .iter()
            .map(|u| (u.path.as_str(), u))
            .collect();
        for (old, new) in replacements {
            let previous = &inventory_cache[old];
            let codex = previous.agent == "codex";
            let excluded = previous.excluded_ids.iter().filter(|_| codex);
            for id in previous.session_ids.iter().chain(excluded) {
                let replaced = match updates.get(new) {
                    Some(u) => {
                        u.rows.iter().any(|row| row.canonical_id == *id)
                            || (codex && u.excluded_ids.contains(id))
                    }
                    None => file_cache.get(new).is_some_and(|cached| {
                        cached.session_ids.contains(id)
                            || (codex && cached.excluded_ids.contains(id))
                    }),
                };
                if !replaced && !hidden.ids.contains(id) {
                    let kind = if codex { "Codex" } else { "DSH" };
                    bail!("{kind} replacement did not restore the previous session; archive preserved: {new}");
                }
            }
            removed_paths.push(old.clone());
        }
    }
    for path in removed_paths
        .iter()
        .chain(dirty_db_updates.iter().map(|u| &u.path))
    {
        if let Some(prev) = file_cache.get(path) {
            affected_canonicals.extend(prev.session_ids.iter().chain(&prev.excluded_ids).cloned());
        }
    }
    let reindex_all =
        redact_changed || use_staging || index_changed || redact_rules_changed || needs_repair;
    if reindex_all {
        for cid in db.load_all_canonical_ids_in_sources()? {
            affected_canonicals.insert(cid);
        }
        for cid in db.load_all_canonical_ids_in_sessions()? {
            affected_canonicals.insert(cid);
        }
    }

    let collect_active_exclusions = |fc: &HashMap<String, CachedFileMeta>,
                                     rem: &[String],
                                     dirty: &[DirtyFileUpdate]|
     -> HashSet<String> {
        let rem_set: HashSet<&str> = rem.iter().map(|s| s.as_str()).collect();
        let dirty_set: HashSet<&str> = dirty.iter().map(|u| u.path.as_str()).collect();
        // The deletion guard can recompute this set after dropping updates.
        // Keep privacy exclusions independent of that reduced file list.
        let mut ex = hidden.ids.clone();
        for (p, meta) in fc {
            if !rem_set.contains(p.as_str()) && !dirty_set.contains(p.as_str()) {
                ex.extend(meta.excluded_ids.iter().cloned());
            }
        }
        for u in dirty {
            ex.extend(u.excluded_ids.iter().cloned());
        }
        ex
    };

    // Resolve winners & deletions in memory BEFORE mutating any KB files or writing `build.intent`!
    let resolve_winners = |db_ref: &Database,
                           affected: &HashSet<String>,
                           rem_paths: &[String],
                           dirty_updates: &[DirtyFileUpdate],
                           excluded_canonicals: &HashSet<String>,
                           red: &Redactor|
     -> Result<WinnerResolution> {
        let removed_set: HashSet<&str> = rem_paths.iter().map(|s| s.as_str()).collect();
        let dirty_path_set: HashSet<&str> = dirty_updates.iter().map(|u| u.path.as_str()).collect();
        let mut dirty_by_cid: HashMap<&str, Vec<&SourceRecordRow>> = HashMap::new();
        for u in dirty_updates {
            for r in &u.rows {
                dirty_by_cid.entry(&r.canonical_id).or_default().push(r);
            }
        }
        let mut upserts = Vec::new();
        let mut deletes = Vec::new();
        // A single changed WAL marks a whole SQLite history dirty. Its source
        // cache and exclusions still advance, but unchanged winners already
        // have the right snapshot, search index and chunk positions.
        let mut present = db_ref
            .conn
            .prepare_cached("SELECT 1 FROM sessions WHERE canonical_id=?1")?;
        let mut indexed = db_ref.conn.prepare_cached(
            "SELECT 1 FROM sessions WHERE canonical_id=?1 AND source_path=?2
             AND raw_md_path=?3 AND content_hash=?4",
        )?;
        let mut sorted: Vec<String> = affected.iter().cloned().collect();
        sorted.sort();

        let order_candidates = |candidates: &mut [&SourceRecordRow]| {
            candidates.sort_by(|a, b| {
                b.msgs
                    .cmp(&a.msgs)
                    .then_with(|| b.raw_chars.cmp(&a.raw_chars))
                    .then_with(|| b.source_priority.cmp(&a.source_priority))
                    .then_with(|| a.source_path.cmp(&b.source_path))
            });
        };

        // A new archive has no previous winners or retained copies. Resolve
        // independent sessions in parallel, preserving sorted publication order.
        if existing_sessions_count == 0
            && db_ref.conn.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM source_records)",
                [],
                |row| row.get::<_, bool>(0),
            )?
        {
            let resolved: Vec<_> = sorted
                .par_iter()
                .map(|cid| {
                    if excluded_canonicals.contains(cid) {
                        return None;
                    }
                    let mut candidates = dirty_by_cid.get(cid.as_str())?.clone();
                    order_candidates(&mut candidates);
                    merge_and_extract_winner(&candidates, red)
                })
                .collect();
            for (cid, clean) in sorted.into_iter().zip(resolved) {
                if let Some(clean) = clean {
                    let rel_raw = raw_snapshot_rel_path(&clean.canonical_id, clean.end);
                    upserts.push((clean, rel_raw, Vec::new()));
                } else {
                    deletes.push(cid);
                }
            }
            return Ok((upserts, deletes));
        }

        // Fetch old records on the writer connection. When all surviving
        // copies came from this refresh, their lifetimes extend past the
        // SQLite cursor and independent extractions can share a worker pool.
        // Never hold a batch of potentially large old transcripts in memory.
        let mut pending = Vec::new();
        let mut accept = |cid: &String, winner: Option<CleanSession>| -> Result<()> {
            if let Some(clean) = winner {
                let rel_raw = raw_snapshot_rel_path(&clean.canonical_id, clean.end);
                if reindex_all
                    || !indexed.exists([cid, &clean.source_path, &rel_raw, &clean.content_hash])?
                {
                    upserts.push((clean, rel_raw, Vec::new()));
                }
            } else {
                deletes.push(cid.clone());
            }
            Ok(())
        };
        for cid in &sorted {
            if excluded_canonicals.contains(cid) {
                accept(cid, None)?;
                continue;
            }
            let previous = db_ref.load_source_records_for_canonical(cid)?;
            let mut retained: Vec<_> = previous
                .iter()
                .filter(|r| {
                    !removed_set.contains(r.source_path.as_str())
                        && !dirty_path_set.contains(r.source_path.as_str())
                })
                .collect();
            let dirty_only = retained.is_empty();
            let mut updated = dirty_by_cid.remove(cid.as_str()).unwrap_or_default();
            let candidates = if dirty_only {
                order_candidates(&mut updated);
                &updated
            } else {
                retained.extend(updated.iter().copied());
                order_candidates(&mut retained);
                &retained
            };
            // Compare the complete ordered input, not just the selected body:
            // other copies can supply titles, workspaces and timestamps. An
            // unexcluded session may still need to be restored to the index.
            if !reindex_all
                && !candidates.is_empty()
                && previous.iter().eq(candidates.iter().copied())
                && present.exists([cid])?
            {
                continue;
            }
            if dirty_only && !candidates.is_empty() && sorted.len() >= 8 {
                pending.push((cid, updated));
            } else {
                accept(cid, merge_and_extract_winner(candidates, red))?;
            }
        }
        if !pending.is_empty() {
            for batch in pending.chunks(128) {
                let winners: Vec<_> = batch
                    .par_iter()
                    .map(|(_, candidates)| merge_and_extract_winner(candidates, red))
                    .collect();
                for ((cid, _), winner) in batch.iter().zip(winners) {
                    accept(cid, winner)?;
                }
            }
            // Interleave deferred and immediate rows in original key order.
            // This also preserves the assignment of doc and chunk rowids.
            upserts.sort_unstable_by(|a, b| a.0.canonical_id.cmp(&b.0.canonical_id));
            deletes.sort_unstable();
        }
        Ok((upserts, deletes))
    };

    let mut active_excluded =
        collect_active_exclusions(&file_cache, &removed_paths, &dirty_db_updates);
    let (mut to_upsert, mut to_delete) = resolve_winners(
        &db,
        &affected_canonicals,
        &removed_paths,
        &dirty_db_updates,
        &active_excluded,
        &redactor,
    )?;

    let mut staging_deleted_count = 0usize;
    if use_staging {
        let new_ids: HashSet<&str> = to_upsert
            .iter()
            .map(|(c, _, _)| c.canonical_id.as_str())
            .collect();
        staging_deleted_count = prev_live_session_ids
            .iter()
            .filter(|cid| !new_ids.contains(cid.as_str()))
            .count();
        let non_excluded_staging_deletes = prev_live_session_ids
            .iter()
            .filter(|cid| !new_ids.contains(cid.as_str()) && !active_excluded.contains(*cid))
            .count();
        if !opts.allow_prune {
            let (prev_populated, vanished_populated) =
                count_populated_files(&prev_live_file_cache, &removed_paths[..deleted_count]);
            if let Some(reason) = check_deletion_circuit_breaker(
                prev_populated,
                vanished_populated,
                prev_live_session_ids.len(),
                non_excluded_staging_deletes,
            ) {
                drop(db);
                bail!("aborting full/migration build: {reason}");
            }
        }
    } else if !opts.allow_prune {
        let (prev_populated, vanished_populated) =
            count_populated_files(&file_cache, &removed_paths[..deleted_count]);
        let non_excluded_deletes = to_delete
            .iter()
            .filter(|cid| !active_excluded.contains(*cid))
            .count();
        if let Some(reason) = check_deletion_circuit_breaker(
            prev_populated,
            vanished_populated,
            existing_sessions_count,
            non_excluded_deletes,
        ) {
            warnings.push(reason);
            let del_set: HashSet<String> = to_delete
                .iter()
                .filter(|cid| !active_excluded.contains(*cid))
                .cloned()
                .collect();
            let mut preserved_affected: HashSet<String> = HashSet::new();
            for cid in &affected_canonicals {
                if !del_set.contains(cid) {
                    preserved_affected.insert(cid.clone());
                }
            }
            dirty_db_updates.retain(|u| {
                !file_cache
                    .get(&u.path)
                    .is_some_and(|meta| meta.session_ids.iter().any(|cid| del_set.contains(cid)))
            });
            removed_paths.clear();
            active_excluded =
                collect_active_exclusions(&file_cache, &removed_paths, &dirty_db_updates);
            let (u2, d2) = resolve_winners(
                &db,
                &preserved_affected,
                &removed_paths,
                &dirty_db_updates,
                &active_excluded,
                &redactor,
            )?;
            to_upsert = u2;
            to_delete = d2;
        }
    }

    // In incremental mode, mark build_in_progress BEFORE mutating live files or live DB.
    // In staging mode, ALL staged files & staged DB are built inside `_system/staging` first
    // so `kb_root` stays 100% untouched if anything fails before promotion!
    if !use_staging {
        atomic_write_durable(&intent_path, &format!("pid={}\n", std::process::id()))?;
        db.set_meta("build_in_progress", "1")?;
    }

    for path in &removed_paths {
        plans.update(path, None);
    }
    plans.save(&db)?;
    drop(plans);
    if !new_secret_cache_entries.is_empty() {
        db.upsert_file_secret_cache(&new_secret_cache_entries)?;
    }
    drop(new_secret_cache_entries);

    // Parsed rows were already sanitized with the new context. Scrub only
    // retained copies so a changed row is never written twice.
    let mut source_record_changes = 0;
    if redact_changed {
        let replaced: Vec<_> = removed_paths
            .iter()
            .map(String::as_str)
            .chain(dirty_db_updates.iter().map(|u| u.path.as_str()))
            .collect();
        source_record_changes += db.re_redact_source_records(&redactor, &replaced)?;
        let (u2, d2) = resolve_winners(
            &db,
            &affected_canonicals,
            &removed_paths,
            &dirty_db_updates,
            &active_excluded,
            &redactor,
        )?;
        to_upsert = u2;
        to_delete = d2;
    }

    finish_stage("resolve");
    let out_root = if use_staging {
        staging_dir.as_path()
    } else {
        kb_root
    };
    let sessions_upserted = to_upsert.len();
    // On a new database the input is complete. Index the final tags on
    // the first insert instead of deleting and re-tokenizing every FTS row.
    if use_staging {
        anyhow::ensure!(
            existing_sessions_count == 0,
            "staging database is not empty"
        );
    }
    // Avoid replacing an entire FTS row just to attach the final tags.
    // Reading the unchanged topic inputs pays for itself on bulk updates,
    // but not for a single appended file. Deletions use the post-commit
    // view, including its normal cluster-cache cleanup.
    let fresh = use_staging || matches!(schema_state, SchemaState::Fresh);
    let bulk = sessions_upserted >= 32
        && existing_sessions_count <= sessions_upserted.saturating_mul(16)
        && to_delete.is_empty();
    // Render the same immutable winners while SQLite prepares its transaction.
    // Live builds still publish the snapshots before COMMIT. Private staging
    // can finish them later, but always joins before the first promotion.
    // Only reuse files on platforms where the link count was checked.
    let existing_snapshots = (cfg!(unix)
        && use_staging
        && opts.force
        && !private_publish
        && !prev_intent_leftover
        && matches!(schema_state, SchemaState::Current))
    .then_some(kb_root);
    let mut retained = RetainedSnapshots::new();
    enum Writer<'a> {
        Deferred(&'a mut Database),
        Staged(crate::db::PendingChanges<'a>),
    }
    let mut substrings = None;
    let ((deleted_raw_paths, applied, direct), planned) = thread::scope(|scope| -> Result<_> {
        // A fresh plan only reads the winners. Keep that computation off
        // the writer thread while SQLite stages the source records. On a
        // plan error, dropping the pending transaction rolls it back.
        let (planned, writer) = if fresh && sessions_upserted >= 256 {
            let mut plan = None;
            let staged = rayon::in_place_scope(|pool| {
                pool.spawn(|_| plan = Some(plan_updates(cfg, &mut to_upsert, &tokenizer, None)));
                db.stage_sources(&removed_paths, &dirty_db_updates)
            });
            (
                Some(plan.expect("scoped topic plan finished")?),
                Writer::Staged(staged?),
            )
        } else {
            let planned = if fresh || bulk {
                Some(plan_updates(
                    cfg,
                    &mut to_upsert,
                    &tokenizer,
                    (!fresh).then_some(&db),
                )?)
            } else {
                None
            };
            (planned, Writer::Deferred(&mut db))
        };
        let snapshots = || {
            if use_staging {
                stage_snapshots(out_root, &to_upsert, &redactor, existing_snapshots)
            } else {
                write_snapshots(out_root, &to_upsert, &redactor)?;
                Ok(RetainedSnapshots::new())
            }
        };
        let mut worker = if sessions_upserted >= 64 && rayon::current_thread_index().is_none() {
            thread::Builder::new().spawn_scoped(scope, snapshots).ok()
        } else {
            None
        };
        if worker.is_none() {
            retained = snapshots()?;
        }
        let mut finish = || -> Result<()> {
            if let Some(handle) = worker.take() {
                retained = handle
                    .join()
                    .unwrap_or_else(|e| std::panic::resume_unwind(e))?;
            }
            Ok(())
        };
        let mut spans = Vec::new();
        let result = rayon::in_place_scope(|pool| {
            if fresh {
                pool.spawn(|_| spans = crate::recall::prepare_inbox_spans(&dirty_db_updates));
                pool.spawn(|_| {
                    substrings = crate::recall::prepare_substrings(&to_upsert, &dirty_db_updates)
                });
            }
            let changes = match writer {
                Writer::Staged(tx) => tx,
                Writer::Deferred(db) => db.stage_sources(&removed_paths, &dirty_db_updates)?,
            };
            changes.commit_after_snapshots(&to_delete, &to_upsert, &tokenizer, &mut || {
                if use_staging {
                    Ok(())
                } else {
                    finish()
                }
            })
        });
        if result.is_err() {
            finish()?;
        }
        let result = result?;
        crate::recall::refresh_inbox_spans(
            &db,
            to_upsert.iter().map(|(s, _, _)| s.canonical_id.as_str()),
            spans,
        )?;
        db.update_health()?;
        finish()?;
        Ok((result, planned))
    })?;
    source_record_changes += applied;
    // Source rows are no longer needed. On a fresh build the winners
    // can now move into the wiki and search projections.
    drop(dirty_db_updates);
    let sessions_deleted = if use_staging {
        staging_deleted_count
    } else {
        deleted_raw_paths.len()
    };

    finish_stage("index");
    let all_sessions = if fresh && sessions_upserted >= crate::recall::MIN_PROJECTION_SESSIONS {
        crate::recall::project_new_archive(&db, to_upsert)?
    } else {
        drop(to_upsert);
        view_sessions(&db)?
    };
    let sessions_total = all_sessions.len();
    crate::recall::refresh_substring_blocks(&db, sessions_total, substrings.filter(|_| direct))?;

    let (topic_pages_count, archive_pages_count, graph_edges_count, gate, new_wiki_files) =
        rebuild_wiki_and_graph(
            cfg,
            out_root,
            &kb_root.join("wiki"),
            !use_staging,
            &mut db,
            &all_sessions,
            &tokenizer,
            &redactor,
            &prev_manifest.wiki_files,
            manifest_corrupt,
            planned,
        )?;

    let active_raw_set: HashSet<String> = all_sessions.into_iter().map(|s| s.raw_md_path).collect();
    crate::recall::refresh_search_projection(&db, sessions_total)?;
    finish_stage("views");
    // Compute retained raw files & pending cleanup
    let mut retained_raw_files: Vec<String> = active_raw_set.iter().cloned().collect();
    retained_raw_files.sort();
    retained_raw_files.dedup();

    let mut pending_cleanup: Vec<String> = Vec::new();
    let mut prune_candidates: HashSet<String> = HashSet::new();
    for old_raw in prev_manifest
        .raw_files
        .iter()
        .chain(prev_manifest.pending_cleanup.iter())
        .chain(deleted_raw_paths.iter())
    {
        prune_candidates.insert(old_raw.clone());
    }
    if use_staging || manifest_corrupt || needs_repair {
        let raw_dir = kb_root.join("raw");
        if raw_dir.is_dir() {
            for entry in WalkDir::new(&raw_dir).into_iter().flatten() {
                if entry.file_type().is_file() {
                    if let Ok(rel) = entry.path().strip_prefix(kb_root) {
                        let rel_s = rel.to_string_lossy().replace('\\', "/");
                        if !active_raw_set.contains(&rel_s) {
                            prune_candidates.insert(rel_s);
                        }
                    }
                }
            }
        }
    }

    if redact_changed || sessions_deleted > 0 {
        let _ = db.optimize_fts();
    }

    db.set_meta("pipeline_fingerprint", &pipeline_fp)?;
    db.set_meta("tokenizer_fingerprint", &tokenizer_fp)?;
    policy.stamp(&db, &hidden)?;
    db.set_meta("redact_fingerprint", &redact_fp)?;
    db.set_meta("redact_rules_version", REDACT_RULES_VERSION)?;
    db.set_meta("build_in_progress", "0")?;

    if !use_staging && redact_changed {
        let _ = db.checkpoint_truncate();
    }

    if use_staging {
        // Save staged manifest and flush/close staged DB BEFORE touching live `kb_root`!
        save_manifest(
            &staging_dir,
            &ManagedManifest {
                raw_files: retained_raw_files.clone(),
                wiki_files: new_wiki_files.clone(),
                pending_cleanup: Vec::new(),
            },
        )?;
        db.checkpoint_and_close()?;

        // Check the entire generation before replacing any live file, including the DB.
        let managed = retained_raw_files.iter().chain(&new_wiki_files);
        if managed.clone().any(|rel| !is_safe_manifest_rel_path(rel)) {
            bail!("invalid managed path in staged archive");
        }
        let staged_files = managed
            .map(String::as_str)
            .filter(|rel| !retained.contains_key(*rel))
            .chain([
                "_system/engram.db",
                "index.md",
                "_system/graph.json",
                "_system/gate.json",
                "_system/manifest.json",
            ]);
        let staged_files: Vec<_> = staged_files.collect();
        check_staged_files(kb_root, &staging_dir, &staged_files)?;
        for rel in [
            "_system/build.intent",
            "_system/last_build.json",
            "_system/engram.db-wal",
            "_system/engram.db-shm",
            "_system/engram.db-journal",
        ] {
            check_promotion_target(kb_root, rel)?;
        }

        let needs_backup = !private_publish && live_db_path.try_exists()?;
        if !retained.is_empty() && !needs_backup {
            bail!("live database unavailable while reusing snapshots");
        }
        if private_publish {
            check_promotion_target(kb_root, crate::privacy::FILE)?;
            for target in crate::privacy::ARCHIVE_BACKUPS {
                check_promotion_target(kb_root, target)?;
            }
            crate::bindings::Bindings::load(&Database::open_readonly(kb_root)?)?;
            crate::memory::validate_store(kb_root)?;
        } else if needs_backup {
            let backup = "_system/engram.db.bak";
            check_promotion_target(kb_root, backup)?;
            let staged_backup = staging_dir.join(backup);
            let scrubbed = prepare_backup(
                kb_root,
                &retained,
                &live_db_path,
                &staged_backup,
                live_had_legacy_secret_cache,
            )?;
            if scrubbed {
                warnings.push(
                    "legacy plaintext file_secret_cache was scrubbed from the migrated database and engram.db.bak (please review/clean any older external backups)".to_string(),
                );
            }
            fs::rename(staged_backup, kb_root.join(backup)).context("failed to publish backup")?;
        }

        // From here on, an interrupted promotion must block reads until the next repair.
        atomic_write_durable(&intent_path, &format!("pid={}\n", std::process::id()))?;
        if private_publish {
            policy.publish(kb_root, &hidden.ids)?;
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let p = PathBuf::from(format!("{}{suffix}", live_db_path.display()));
            if p.exists() {
                fs::remove_file(&p).with_context(|| {
                    format!("failed removing live sqlite sidecar {}", p.display())
                })?;
            }
        }
        publish_staged_files(kb_root, &staging_dir, &staged_files)?;

        // Prune obsolete managed wiki pages & stale raw snapshots from live KB (preserving unmanaged wiki files!)
        let new_wiki_set: HashSet<String> = new_wiki_files.iter().cloned().collect();
        let mut managed_prev_wiki: HashSet<String> =
            prev_manifest.wiki_files.iter().cloned().collect();
        if manifest_corrupt {
            collect_generated_wiki_files(&kb_root.join("wiki"), &mut managed_prev_wiki);
        }
        for old_w in managed_prev_wiki {
            if !new_wiki_set.contains(&old_w) && is_safe_manifest_rel_path(&old_w) {
                if let Err(e) = remove_managed_file(kb_root, &old_w) {
                    warnings.push(format!("failed removing stale wiki {old_w}: {e}"));
                    pending_cleanup.push(old_w);
                }
            }
        }
        for old_raw in prune_candidates {
            if !is_safe_manifest_rel_path(&old_raw) {
                warnings.push(format!("ignored unsafe manifest path: {old_raw}"));
                continue;
            }
            if !active_raw_set.contains(&old_raw) && !new_wiki_set.contains(&old_raw) {
                if let Err(e) = remove_managed_file(kb_root, &old_raw) {
                    warnings.push(format!("failed removing stale file {old_raw}: {e}"));
                    pending_cleanup.push(old_raw);
                }
            }
        }
        if !pending_cleanup.is_empty() {
            if private_publish {
                anyhow::bail!("incomplete privacy cleanup; repair file permissions and rebuild");
            }
            pending_cleanup.sort();
            pending_cleanup.dedup();
            save_manifest(
                kb_root,
                &ManagedManifest {
                    raw_files: retained_raw_files,
                    wiki_files: new_wiki_files,
                    pending_cleanup,
                },
            )?;
        }
        if let Some(mut g) = staging_guard.take() {
            g.disarm();
        }
        let _ = fs::remove_dir_all(&staging_dir);
    } else {
        for old_raw in prune_candidates {
            if !is_safe_manifest_rel_path(&old_raw) {
                warnings.push(format!("ignored unsafe manifest path: {old_raw}"));
                continue;
            }
            if !active_raw_set.contains(&old_raw) && !new_wiki_files.contains(&old_raw) {
                if let Err(e) = remove_managed_file(kb_root, &old_raw) {
                    warnings.push(format!("failed removing stale file {old_raw}: {e}"));
                    pending_cleanup.push(old_raw);
                }
            }
        }
        pending_cleanup.sort();
        pending_cleanup.dedup();
        save_manifest(
            kb_root,
            &ManagedManifest {
                raw_files: retained_raw_files,
                wiki_files: new_wiki_files,
                pending_cleanup,
            },
        )?;
    }

    // Clear build intent ONLY after DB + files + manifest are fully consistent!
    let _ = fs::remove_file(&intent_path);

    // Redact warnings before persisting `last_build.json` so parse-error snippets can never leak secrets.
    let safe_warnings: Vec<String> = warnings.into_iter().map(|w| redactor.redact(&w)).collect();

    finish_stage("publish");
    let summary = BuildSummary {
        elapsed_ms: t0.elapsed().as_millis(),
        timings_ms,
        sources_found: sources.len(),
        files_total,
        files_parsed,
        files_appended,
        jsonl_bytes_reused,
        source_record_changes,
        secret_scan_bytes_reused: scan_out.reused,
        files_skipped_cached,
        files_failed,
        sessions_total,
        sessions_upserted,
        sessions_deleted,
        topic_pages: topic_pages_count,
        archive_pages: archive_pages_count,
        graph_edges: graph_edges_count,
        secrets_masked,
        warnings: safe_warnings,
        gate,
    };
    atomic_write_durable(
        &kb_root.join("_system").join("last_build.json"),
        &serde_json::to_string_pretty(&summary)?,
    )?;
    Ok(summary)
}

/// Deterministic winner selection across all surviving source records for the same `canonical_id`.
/// Input `candidates` is already sorted by `(msgs DESC, raw_chars DESC, source_priority DESC, source_path ASC)`.
fn merge_and_extract_winner(
    candidates: &[&SourceRecordRow],
    redactor: &Redactor,
) -> Option<CleanSession> {
    let winner = candidates.first()?;

    let mut title = winner.title.clone();
    let mut title_src = winner.title_src.clone();
    let mut cwd = winner.cwd.clone();
    let mut start = winner.start;
    let mut end = winner.end;

    for other in candidates.iter().skip(1) {
        if title.is_empty() && !other.title.is_empty() {
            title = other.title.clone();
            title_src = other.title_src.clone();
        }
        if cwd.is_empty() && !other.cwd.is_empty() {
            cwd = other.cwd.clone();
        }
        if other.start > 0.0 && (start == 0.0 || other.start < start) {
            start = other.start;
        }
        if other.end > end {
            end = other.end;
        }
    }

    let mut prompts = Vec::new();
    for p in &winner.prompts {
        let c = redactor.redact(p);
        if !c.is_empty() && prompts.last().map(|s: &String| s.as_str()) != Some(c.as_str()) {
            prompts.push(c);
        }
    }
    let asst: Vec<String> = winner
        .asst
        .iter()
        .map(|a| redactor.redact(a))
        .filter(|s| !s.is_empty())
        .collect();

    title = redactor.redact(&title);
    cwd = redactor.redact(&cwd);
    if title.is_empty() {
        title = prompts
            .iter()
            .find(|p| p.chars().count() >= 6)
            .or_else(|| prompts.first())
            .map(|p| clip_str(p.lines().next().unwrap_or(p), 48))
            .unwrap_or_else(|| "(untitled)".to_string());
    }
    if prompts.is_empty() && title == "(untitled)" {
        return None;
    }

    let (raw_chars, tokens) = message_stats(&prompts, &asst);
    let conclusions = extract_turn_conclusions(&winner.prompts, &winner.asst, &winner.timeline, 14);
    let artifacts = extract_artifacts(&prompts, &asst, 12);

    let mut hasher = Sha256::new();
    hasher.update(INDEX_RULES_VERSION.as_bytes());
    hasher.update(b"|");
    hasher.update(REDACT_RULES_VERSION.as_bytes());
    hasher.update(b"|");
    hasher.update(winner.canonical_id.as_bytes());
    hasher.update(b"|");
    hasher.update(winner.agent.as_bytes());
    hasher.update(b"|");
    hasher.update(title.as_bytes());
    hasher.update(b"|");
    hasher.update(title_src.as_bytes());
    hasher.update(b"|");
    hasher.update(cwd.as_bytes());
    hasher.update(start.to_bits().to_le_bytes());
    hasher.update(end.to_bits().to_le_bytes());
    hasher.update(winner.msgs.to_le_bytes());
    hasher.update(raw_chars.to_le_bytes());
    hasher.update(tokens.to_le_bytes());
    hasher.update(prompts.len().to_le_bytes());
    for p in &prompts {
        hasher.update(p.len().to_le_bytes());
        hasher.update(p.as_bytes());
    }
    hasher.update(asst.len().to_le_bytes());
    for a in &asst {
        hasher.update(a.len().to_le_bytes());
        hasher.update(a.as_bytes());
    }
    hasher.update(conclusions.len().to_le_bytes());
    hasher.update(serde_json::to_vec(&winner.timeline).expect("typed turn metadata"));
    for c in &conclusions {
        hasher.update(c.kind.len().to_le_bytes());
        hasher.update(c.kind.as_bytes());
        hasher.update(c.text.len().to_le_bytes());
        hasher.update(c.text.as_bytes());
    }
    hasher.update(artifacts.len().to_le_bytes());
    for a in &artifacts {
        hasher.update(a.kind.len().to_le_bytes());
        hasher.update(a.kind.as_bytes());
        hasher.update(a.value.len().to_le_bytes());
        hasher.update(a.value.as_bytes());
    }
    let content_hash = hex::encode(hasher.finalize())[..16].to_string();

    Some(CleanSession {
        canonical_id: winner.canonical_id.clone(),
        id: winner.native_id.clone(),
        title,
        title_src,
        cwd,
        start,
        end,
        msgs: winner.msgs,
        prompts,
        asst,
        agent: winner.agent.clone(),
        source_path: winner.source_path.clone(),
        raw_chars,
        tokens,
        conclusions,
        artifacts,
        tags: Vec::new(),
        entities: Vec::new(),
        content_hash,
    })
}

fn collect_generated_wiki_files(wiki_dir: &Path, out: &mut HashSet<String>) {
    if let Ok(rd) = fs::read_dir(wiki_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("md"))
                    .unwrap_or(false)
            {
                if let Ok(head) = fs::read_to_string(&p) {
                    if head.starts_with("---\n") && head.contains("generated_by: engram/") {
                        if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                            out.insert(format!("wiki/{fname}"));
                        }
                    }
                }
            }
        }
    }
}

// Wiki, graph and gate generation use the prompts, conclusions and artifacts.
// Validate assistant previews as usual, but never keep the whole archive's
// previews in memory alongside those summaries.
fn view_sessions(db: &Database) -> Result<Vec<StoredSession>> {
    db.view_sessions()
}

struct TopicInput<'a> {
    end: f64,
    canonical_id: &'a str,
    title: &'a str,
    content_hash: &'a str,
    prompts: std::borrow::Cow<'a, [String]>,
}

struct TopicPlan {
    new_term_upserts: Vec<(String, CachedClusterTerms)>,
    stale_term_cids: Vec<String>,
    session_to_entities: HashMap<String, Vec<String>>,
    session_to_topics: HashMap<String, Vec<String>>,
    topic_to_sessions: HashMap<String, Vec<String>>,
    final_topics: Vec<String>,
    leftovers: Vec<String>,
}

struct WikiPage<'a> {
    title: std::borrow::Cow<'a, str>,
    slug: String,
    members: std::borrow::Cow<'a, [String]>,
    archive: bool,
}

// Both the initial insert and the final rendering must allocate slugs in
// the same order, including title collisions and newest-first month pages.
fn plan_pages<'a>(
    topics: &'a [String],
    members: &'a HashMap<String, Vec<String>>,
    leftovers: &[String],
    end: &dyn Fn(&str) -> Option<f64>,
    mut used: HashSet<String>,
) -> Vec<WikiPage<'a>> {
    let mut pages = Vec::new();
    for topic in topics {
        if let Some(cids) = members.get(topic) {
            pages.push(WikiPage {
                title: topic.as_str().into(),
                slug: unique_slug(topic, &mut used),
                members: cids.as_slice().into(),
                archive: false,
            });
        }
    }
    let mut by_month: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for cid in leftovers {
        if let Some(ts) = end(cid) {
            by_month.entry(format_ym(ts)).or_default().push(cid.clone());
        }
    }
    for (ym, cids) in by_month.into_iter().rev() {
        pages.push(WikiPage {
            title: format!("{ym} 会话档案").into(),
            slug: unique_slug(&format!("archive-{ym}"), &mut used),
            members: cids.into(),
            archive: true,
        });
    }
    pages
}

fn page_links(pages: &[WikiPage<'_>]) -> HashMap<String, Vec<String>> {
    let mut links: HashMap<String, Vec<String>> = HashMap::new();
    for page in pages {
        for cid in page.members.iter() {
            links
                .entry(cid.clone())
                .or_default()
                .push(page.slug.clone());
        }
    }
    links
}

// Match the post-commit view's (end DESC, canonical_id ASC) order and
// prompt sampling. Only read the narrow inputs of unchanged rows. Changed
// winners must completely replace the old values, even on a title change.
fn plan_updates(
    cfg: &Config,
    rows: &mut [SessionUpsertEntry],
    tokenizer: &Tokenizer,
    previous: Option<&Database>,
) -> Result<TopicPlan> {
    let mut retained = Vec::new();
    let mut cache = HashMap::new();
    if let Some(db) = previous {
        let changed: HashSet<_> = rows
            .iter()
            .map(|(s, _, _)| s.canonical_id.as_str())
            .collect();
        let mut select = db.conn.prepare(
            "SELECT canonical_id, end_ts, title, content_hash, prompts_json FROM sessions",
        )?;
        let mut cursor = select.query([])?;
        while let Some(row) = cursor.next()? {
            let cid = row.get_ref(0)?.as_str()?;
            if !changed.contains(cid) {
                retained.push((
                    cid.to_owned(),
                    row.get::<_, f64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    serde_json::from_str::<Vec<String>>(row.get_ref(4)?.as_str()?)?,
                ));
            }
        }
        cache = db.load_session_cluster_terms()?;
    }

    let mut input: Vec<_> = rows
        .iter()
        .map(|(s, _, _)| TopicInput {
            end: s.end,
            canonical_id: &s.canonical_id,
            title: &s.title,
            content_hash: &s.content_hash,
            prompts: std::borrow::Cow::Owned(crate::db::sample_prompts(&s.prompts, 16)),
        })
        .collect();
    input.extend(
        retained
            .iter()
            .map(|(id, end, title, hash, prompts)| TopicInput {
                end: *end,
                canonical_id: id,
                title,
                content_hash: hash,
                prompts: std::borrow::Cow::Borrowed(prompts),
            }),
    );
    input.sort_unstable_by(|a, b| {
        b.end
            .partial_cmp(&a.end)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.canonical_id.cmp(b.canonical_id))
    });
    let plan = plan_topics(cfg, &input, tokenizer, cache);
    // Reserve unmanaged names and reconcile actual links in the final pass.
    let mut links = if rows.len() >= 64 {
        let ends: HashMap<_, _> = if plan.leftovers.is_empty() {
            HashMap::new()
        } else {
            input.iter().map(|s| (s.canonical_id, s.end)).collect()
        };
        page_links(&plan_pages(
            &plan.final_topics,
            &plan.topic_to_sessions,
            &plan.leftovers,
            &|cid| ends.get(cid).copied(),
            HashSet::new(),
        ))
    } else {
        HashMap::new()
    };
    drop(input);
    for (s, _, pages) in rows {
        *pages = links.remove(&s.canonical_id).unwrap_or_default();
        s.tags = plan
            .session_to_topics
            .get(&s.canonical_id)
            .cloned()
            .unwrap_or_default();
        s.entities = plan
            .session_to_entities
            .get(&s.canonical_id)
            .cloned()
            .unwrap_or_default();
    }
    Ok(plan)
}

fn plan_topics(
    cfg: &Config,
    sessions: &[TopicInput<'_>],
    tokenizer: &Tokenizer,
    cached_terms: HashMap<String, CachedClusterTerms>,
) -> TopicPlan {
    let n_sessions = sessions.len();

    // A term's postings are already in session order. Coalesce the votes
    // from all spellings and both fields in the last posting, so each
    // session contributes to document frequency at most once.
    #[derive(Default)]
    struct Term {
        votes: HashMap<String, usize>,
        title_count: usize,
        postings: Vec<(usize, f64)>,
    }
    let mut index = HashMap::<String, Term>::new();

    let tok_fp = cfg.tokenizer_fingerprint();
    let mut new_term_upserts: Vec<(String, CachedClusterTerms)> = Vec::new();
    let active_cids: HashSet<&str> = sessions.iter().map(|s| s.canonical_id).collect();
    let stale_term_cids: Vec<String> = cached_terms
        .keys()
        .filter(|cid| !active_cids.contains(cid.as_str()))
        .cloned()
        .collect();

    // Cache misses are independent. Consume results in the original session
    // order to keep frequency totals, tie-breaks and database writes stable.
    use std::borrow::Cow;
    let terms = sessions.chunks(128).flat_map(|batch| {
        let cached: Vec<_> = batch
            .iter()
            .map(|s| {
                cached_terms
                    .get(s.canonical_id)
                    .filter(|c| c.content_hash == s.content_hash && c.tok_fp == tok_fp)
            })
            .collect();
        let prepare = |i: usize| {
            let s = &batch[i];
            if let Some(terms) = cached[i] {
                return Cow::Borrowed(terms);
            }
            Cow::Owned(CachedClusterTerms {
                content_hash: s.content_hash.to_owned(),
                tok_fp: tok_fp.clone(),
                title_terms: tokenizer.extract_topic_terms(s.title),
                prompt_terms: tokenizer.extract_topic_terms(&s.prompts.join("\n")),
            })
        };
        // A single append normally leaves most batches fully cached.
        let prepared: Vec<_> = if cached.iter().filter(|v| v.is_none()).nth(1).is_some() {
            (0..batch.len()).into_par_iter().map(prepare).collect()
        } else {
            (0..batch.len()).map(prepare).collect()
        };
        batch.iter().zip(prepared)
    });
    for (row, (s, entry)) in terms.enumerate() {
        // Visit the title first. A new posting in this pass also marks the
        // first title occurrence, even when the same word varies in case.
        for (field, title) in [(&entry.title_terms, true), (&entry.prompt_terms, false)] {
            let weight = if title { 3 } else { 1 };
            for (text, &count) in field {
                let term = index.entry(text.to_lowercase()).or_default();
                let votes = count * weight;
                if let Some(existing) = term.votes.get_mut(text) {
                    *existing += votes;
                } else {
                    term.votes.insert(text.clone(), votes);
                }
                let score = count as f64 * weight as f64;
                match term.postings.last_mut() {
                    Some((last, total)) if *last == row => *total += score,
                    _ => {
                        term.title_count += usize::from(title);
                        term.postings.push((row, score));
                    }
                }
            }
        }
        if let Cow::Owned(terms) = entry {
            new_term_upserts.push((s.canonical_id.to_owned(), terms));
        }
    }

    let display_name: HashMap<_, _> = index
        .iter_mut()
        .map(|(low, term)| {
            let best = std::mem::take(&mut term.votes)
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(name, _)| name)
                .unwrap_or_else(|| low.clone());
            (low.clone(), best)
        })
        .collect();
    let max_df = ((n_sessions as f64) * cfg.clustering.max_topic_df_ratio)
        .ceil()
        .max(14.0) as usize;
    let min_df = cfg.clustering.min_sessions_per_topic.max(2);

    // Compute IDF once per term. Borrow labels until the final top lists
    // are known; only those labels need to be stored with every session.
    let mut entities = vec![Vec::new(); n_sessions];
    let mut topic_candidates = Vec::new();
    for (low, term) in &index {
        let d = term.postings.len();
        let idf = (((n_sessions + 1) as f64) / (d as f64 + 0.5)).ln().max(0.1);
        let disp = display_name[low].as_str();
        for &(row, weight) in &term.postings {
            entities[row].push((disp, weight * idf));
        }
        if d < min_df || (n_sessions >= 20 && d > max_df) {
            continue;
        }
        let td = term.title_count;
        if !disp.is_ascii() && disp.chars().count() == 2 && td == 0 && d < 3 {
            continue;
        }
        let len_bonus = (disp.chars().count() as f64 + 1.0).ln();
        let score = (td as f64 * 4.0 + d as f64) * idf * len_bonus;
        topic_candidates.push((low.as_str(), score));
    }
    let by_score = |a: &(&str, f64), b: &(&str, f64)| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(b.0))
    };
    topic_candidates.sort_unstable_by(by_score);
    topic_candidates.truncate(cfg.clustering.max_topics);

    let mut session_to_entities = HashMap::with_capacity(n_sessions);
    for (s, mut list) in sessions.iter().zip(entities) {
        list.sort_unstable_by(by_score);
        session_to_entities.insert(
            s.canonical_id.to_owned(),
            list.into_iter()
                .take(8)
                .map(|(e, _)| e.to_owned())
                .collect(),
        );
    }

    let mut matches = vec![Vec::new(); n_sessions];
    for &(low, score) in &topic_candidates {
        let gain = 1.0 + score.ln().max(0.0);
        for &(row, weight) in &index[low].postings {
            matches[row].push((display_name[low].as_str(), weight * gain));
        }
    }
    let mut pass1_counts = HashMap::<&str, usize>::new();
    for list in &mut matches {
        list.sort_unstable_by(by_score);
        for &(topic, _) in list.iter().take(cfg.clustering.max_topics_per_session) {
            *pass1_counts.entry(topic).or_default() += 1;
        }
    }
    let valid_topics: Vec<String> = topic_candidates
        .into_iter()
        .map(|(low, _)| &display_name[low])
        .filter(|t| pass1_counts.get(t.as_str()).copied().unwrap_or(0) >= min_df)
        .cloned()
        .collect();
    let valid_set: HashSet<_> = valid_topics.iter().map(String::as_str).collect();

    let mut topic_to_sessions: HashMap<String, Vec<String>> = HashMap::new();
    let mut session_to_topics: HashMap<String, Vec<String>> = HashMap::new();
    let mut leftovers: Vec<String> = Vec::new();
    for (s, list) in sessions.iter().zip(matches) {
        let assigned: Vec<String> = list
            .into_iter()
            .filter(|(t, _)| valid_set.contains(t))
            .take(cfg.clustering.max_topics_per_session)
            .map(|(t, _)| t.to_owned())
            .collect();
        if assigned.is_empty() {
            leftovers.push(s.canonical_id.to_owned());
        } else {
            for t in &assigned {
                topic_to_sessions
                    .entry(t.clone())
                    .or_default()
                    .push(s.canonical_id.to_owned());
            }
            session_to_topics.insert(s.canonical_id.to_owned(), assigned);
        }
    }

    let final_topics: Vec<String> = valid_topics
        .into_iter()
        .filter(|t| {
            topic_to_sessions
                .get(t)
                .map(|v| v.len() >= min_df)
                .unwrap_or(false)
        })
        .collect();
    TopicPlan {
        new_term_upserts,
        stale_term_cids,
        session_to_entities,
        session_to_topics,
        topic_to_sessions,
        final_topics,
        leftovers,
    }
}

#[allow(clippy::too_many_arguments)]
fn rebuild_wiki_and_graph(
    cfg: &Config,
    out_root: &Path,
    live_wiki_dir: &Path,
    incremental_diff: bool,
    db: &mut Database,
    sessions: &[StoredSession],
    tokenizer: &Tokenizer,
    redactor: &Redactor,
    prev_wiki_files: &[String],
    manifest_corrupt: bool,
    planned: Option<TopicPlan>,
) -> Result<(usize, usize, usize, GateState, Vec<String>)> {
    let TopicPlan {
        new_term_upserts,
        stale_term_cids,
        session_to_entities,
        session_to_topics,
        topic_to_sessions,
        final_topics,
        leftovers,
    } = if let Some(plan) = planned {
        plan
    } else {
        let input: Vec<_> = sessions
            .iter()
            .map(|s| TopicInput {
                end: s.end,
                canonical_id: &s.canonical_id,
                title: &s.title,
                content_hash: &s.content_hash,
                prompts: std::borrow::Cow::Borrowed(&s.prompts),
            })
            .collect();
        plan_topics(cfg, &input, tokenizer, db.load_session_cluster_terms()?)
    };
    db.sync_session_cluster_terms(&new_term_upserts, &stale_term_cids)?;
    drop(new_term_upserts);
    let final_set: HashSet<&String> = final_topics.iter().collect();

    // plan_topics chose exactly one display spelling per lowercase key,
    // shared by both lists. Keep the first six distinct names in order.
    let mut node_counts: HashMap<&str, usize> = HashMap::new();
    let mut edge_acc: HashMap<(&str, &str), Vec<&str>> = HashMap::new();
    for s in sessions {
        let topics = session_to_topics.get(&s.canonical_id).into_iter().flatten();
        let entities = session_to_entities
            .get(&s.canonical_id)
            .into_iter()
            .flatten()
            .take(5);
        let mut names = [""; 6];
        let mut n = 0;
        for name in topics.chain(entities) {
            let name = name.as_str();
            if names[..n].contains(&name) {
                continue;
            }
            *node_counts.entry(name).or_default() += 1;
            for &other in &names[..n] {
                let edge = if other < name {
                    (other, name)
                } else {
                    (name, other)
                };
                edge_acc.entry(edge).or_default().push(&s.canonical_id);
            }
            names[n] = name;
            n += 1;
            if n == names.len() {
                break;
            }
        }
    }

    // Only retained edges need to own their labels and session IDs.
    let mut ranked: Vec<_> = edge_acc
        .into_iter()
        .filter(|(_, ids)| ids.len() >= 2)
        .map(|(edge, mut ids)| {
            ids.sort_unstable();
            ids.dedup();
            (edge, ids)
        })
        .collect();
    ranked.sort_unstable_by(|(a, x), (b, y)| y.len().cmp(&x.len()).then_with(|| a.cmp(b)));
    let graph_edges: Vec<_> = ranked
        .into_iter()
        .take(500)
        .map(|((source, target), ids)| GraphEdge {
            source: source.to_owned(),
            target: target.to_owned(),
            weight: ids.len(),
            sessions: ids.into_iter().map(str::to_owned).collect(),
        })
        .collect();
    let node_counts = node_counts
        .into_iter()
        .map(|(name, count)| (name.to_owned(), count))
        .collect();

    let mut related_topics_map: HashMap<String, Vec<String>> = HashMap::new();
    for e in &graph_edges {
        if final_set.contains(&e.source) && final_set.contains(&e.target) {
            related_topics_map
                .entry(e.source.clone())
                .or_default()
                .push(e.target.clone());
            related_topics_map
                .entry(e.target.clone())
                .or_default()
                .push(e.source.clone());
        }
    }

    let sess_by_cid: HashMap<&str, &StoredSession> = sessions
        .iter()
        .map(|s| (s.canonical_id.as_str(), s))
        .collect();

    let mut all_pages: Vec<TopicPageMeta> = Vec::new();
    let mut used_slugs: HashSet<String> = HashSet::new();

    // Pre-reserve stems of existing unmanaged user files in `wiki/` so generated pages NEVER overwrite them!
    let mut managed_prev_set: HashSet<String> = prev_wiki_files.iter().cloned().collect();
    if manifest_corrupt {
        // Recover which existing wiki files were generated by engram by checking frontmatter `generated_by:`.
        collect_generated_wiki_files(live_wiki_dir, &mut managed_prev_set);
    }

    if let Ok(rd) = fs::read_dir(live_wiki_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("md"))
                    .unwrap_or(false)
            {
                if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                    let rel = format!("wiki/{fname}");
                    if !managed_prev_set.contains(&rel) {
                        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                            used_slugs.insert(stem.to_lowercase());
                        }
                    }
                }
            }
        }
    }

    let pages = plan_pages(
        &final_topics,
        &topic_to_sessions,
        &leftovers,
        &|cid| sess_by_cid.get(cid).map(|s| s.end),
        used_slugs,
    );
    let session_wiki_links = page_links(&pages);
    let mut new_wiki_files: Vec<String> = Vec::with_capacity(pages.len());
    let topic_pages_count = pages.iter().filter(|p| !p.archive).count();
    let archive_pages_count = pages.len() - topic_pages_count;
    for page in pages {
        let rel_path = format!("wiki/{}.md", page.slug);
        let related = if page.archive {
            &[][..]
        } else {
            related_topics_map
                .get(page.title.as_ref())
                .map(|v| &v[..v.len().min(5)])
                .unwrap_or_default()
        };
        let (md, meta) = render_topic_page(
            cfg,
            &page.title,
            &page.slug,
            &rel_path,
            &page.members,
            related,
            &sess_by_cid,
            &session_to_entities,
            page.archive,
            redactor,
        );
        if incremental_diff {
            check_promotion_target(out_root, &rel_path)?;
            atomic_write_if_normalized_changed(
                &out_root.join(&rel_path),
                &md,
                normalize_wiki_for_diff,
            )?;
        } else {
            atomic_write(&out_root.join(&rel_path), &md)?;
        }
        new_wiki_files.push(rel_path);
        all_pages.push(meta);
    }

    // In incremental mode, remove stale managed wiki files directly; staging mode prunes during promotion.
    if incremental_diff {
        let new_wiki_set: HashSet<String> = new_wiki_files.iter().cloned().collect();
        for old_w in &managed_prev_set {
            if !new_wiki_set.contains(old_w)
                && old_w.starts_with("wiki/")
                && is_safe_manifest_rel_path(old_w)
                && remove_managed_file(out_root, old_w).is_err()
            {
                new_wiki_files.push(old_w.clone());
            }
        }
    }

    let tag_updates: Vec<SessionTagUpdate> = sessions
        .iter()
        .filter_map(|s| {
            let tags = session_to_topics
                .get(&s.canonical_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let ents = session_to_entities
                .get(&s.canonical_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let pages = session_wiki_links
                .get(&s.canonical_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let tags_changed = tags != s.tags || ents != s.entities;
            if tags_changed || pages != s.wiki_pages {
                Some((
                    s.doc_id,
                    tags.to_vec(),
                    ents.to_vec(),
                    pages.to_vec(),
                    tags_changed,
                ))
            } else {
                None
            }
        })
        .collect();
    db.update_session_tags_and_pages(&tag_updates, tokenizer)?;

    let gt_hash = {
        let mut h = Sha256::new();
        if let Ok(j) = serde_json::to_string(&(&graph_edges, &all_pages)) {
            h.update(j.as_bytes());
        }
        hex::encode(h.finalize())[..16].to_string()
    };
    let prev_gt_hash = db.get_meta("graph_topics_hash")?.unwrap_or_default();
    if prev_gt_hash != gt_hash {
        db.replace_graph_and_topics(&graph_edges, &all_pages)?;
        db.set_meta("graph_topics_hash", &gt_hash)?;
    }

    let graph = EntityGraph {
        built_at: now_str(),
        nodes: node_counts,
        edges: graph_edges,
    };
    let graph_path = out_root.join("_system").join("graph.json");
    let unchanged = incremental_diff
        && match fs::read_to_string(&graph_path) {
            Ok(existing) => graph_unchanged(&existing, &graph)?,
            Err(_) => false,
        };
    if !unchanged {
        atomic_write(&graph_path, &serde_json::to_string_pretty(&graph)?)?;
    }

    let index_md = render_index(&all_pages, &graph.edges, sessions.len());
    if incremental_diff {
        atomic_write_if_normalized_changed(
            &out_root.join("index.md"),
            &index_md,
            normalize_index_for_diff,
        )?;
    } else {
        atomic_write(&out_root.join("index.md"), &index_md)?;
    }

    let gate = compute_gate(cfg, sessions, &all_pages);
    atomic_write_durable(
        &out_root.join("_system").join("gate.json"),
        &serde_json::to_string_pretty(&gate)?,
    )?;

    new_wiki_files.sort();
    Ok((
        topic_pages_count,
        archive_pages_count,
        graph.edges.len(),
        gate,
        new_wiki_files,
    ))
}

fn yaml_quote(s: &str) -> String {
    let single_line = s.replace(['\r', '\n'], " ");
    serde_json::to_string(&single_line).unwrap_or_else(|_| "\"\"".to_string())
}

fn md_cell(s: &str) -> String {
    s.replace('|', "\\|")
        .replace('`', "'")
        .replace(['\r', '\n'], " ")
}

#[allow(clippy::too_many_arguments)]
fn render_topic_page(
    cfg: &Config,
    title: &str,
    slug: &str,
    rel_path: &str,
    cids: &[String],
    related: &[String],
    sess_by_cid: &HashMap<&str, &StoredSession>,
    session_to_entities: &HashMap<String, Vec<String>>,
    is_archive: bool,
    redactor: &Redactor,
) -> (String, TopicPageMeta) {
    let mut members: Vec<&StoredSession> = cids
        .iter()
        .filter_map(|id| sess_by_cid.get(id.as_str()).copied())
        .collect();
    members.sort_by(|a, b| {
        b.end
            .partial_cmp(&a.end)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.canonical_id.cmp(&b.canonical_id))
    });

    let mut body = String::new();
    body.push_str(&format!("# {title}\n\n"));

    if !related.is_empty() {
        let links: Vec<String> = related.iter().map(|r| format!("[[{r}]]")).collect();
        body.push_str(&format!("> 关联主题：{}\n\n", links.join(" · ")));
    }

    let sec_sessions = if is_archive {
        "## 会话清单"
    } else {
        "## 涉及会话"
    };
    body.push_str(&format!("{sec_sessions}\n\n"));
    body.push_str("| 日期 | 客户端 | 标题 | 会话 ID | 估算 Token |\n");
    body.push_str("|---|---|---|---|---|\n");
    for s in members.iter().take(MAX_WIKI_TABLE_ROWS) {
        let d = format_ymd(s.end);
        body.push_str(&format!(
            "| {d} | `{}` | {} | `{}` | {} |\n",
            md_cell(&s.agent),
            clip_str(&md_cell(&s.title), 60),
            md_cell(&s.canonical_id),
            s.tokens
        ));
    }
    if members.len() > MAX_WIKI_TABLE_ROWS {
        body.push_str(&format!(
            "\n> 注：共 {} 个会话，已仅展示最近 {} 个；更早会话请用 `engram search --tag {}` 检索。\n",
            members.len(),
            MAX_WIKI_TABLE_ROWS,
            title
        ));
    }

    let sec_concl = if is_archive {
        "## 代表性结论"
    } else {
        "## 关键结论与踩坑（待核实线索）"
    };
    body.push_str(&format!("\n{sec_concl}\n\n"));
    let mut concl_count = 0usize;
    for s in &members {
        if s.conclusions.is_empty() {
            continue;
        }
        let d = format_ymd(s.end);
        for c in s.conclusions.iter().take(4) {
            body.push_str(&format!(
                "- [{}] {} （{} · `{}` · `{}`）\n",
                c.kind,
                c.text,
                d,
                md_cell(&s.agent),
                md_cell(&s.canonical_id)
            ));
            concl_count += 1;
            if concl_count >= 36 {
                break;
            }
        }
        if concl_count >= 36 {
            break;
        }
    }
    if concl_count == 0 {
        body.push_str("- 暂无显式标记结论，可通过 `engram show <id>` 展开原会话。\n");
    }

    let mut arts: Vec<(String, String, String)> = Vec::new();
    let mut seen_art = HashSet::new();
    for s in &members {
        for a in &s.artifacts {
            if seen_art.insert(a.value.as_str()) {
                arts.push((a.kind.clone(), a.value.clone(), s.canonical_id.clone()));
                if arts.len() >= 18 {
                    break;
                }
            }
        }
        if arts.len() >= 18 {
            break;
        }
    }
    if !arts.is_empty() {
        body.push_str("\n## 历史产物与命令（执行前请核对当前环境）\n\n");
        for (kind, val, sid) in arts {
            body.push_str(&format!("- `{kind}` `{val}` （`{sid}`）\n"));
        }
    }

    body.push_str(&format!(
        "\n## 更新日志\n\n- {} 由 `{GENERATOR}` 自动汇总（{} 个会话）。\n",
        now_str(),
        members.len()
    ));

    let payload_chars = body.chars().count();
    let payload_tokens = est_tokens(&body);
    let covered_chars: usize = members.iter().map(|s| s.raw_chars).sum();
    let covered_tokens: usize = members.iter().map(|s| s.tokens).sum();
    let read_hint = compute_read_hint(cfg, payload_tokens, covered_tokens, members.len());

    let mut ent_counts: HashMap<&str, usize> = HashMap::new();
    for s in &members {
        if let Some(es) = session_to_entities.get(&s.canonical_id) {
            for e in es {
                *ent_counts.entry(e.as_str()).or_insert(0) += 1;
            }
        }
    }
    let mut top_ents: Vec<(&str, usize)> = ent_counts.into_iter().collect();
    top_ents.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let ents_str = top_ents
        .into_iter()
        .take(8)
        .map(|(e, _)| yaml_quote(e))
        .collect::<Vec<_>>()
        .join(", ");

    let agents: Vec<String> = {
        let mut set: Vec<&str> = members.iter().map(|s| s.agent.as_str()).collect();
        set.sort();
        set.dedup();
        set.into_iter().map(yaml_quote).collect()
    };
    let related_quoted: Vec<String> = related.iter().map(|r| yaml_quote(r)).collect();
    let latest_date = members
        .first()
        .map(|s| format_ymd(s.end))
        .unwrap_or_else(|| format_ymd(0.0));

    let head = format!(
        "---\ntitle: {}\ndate: {latest_date}\ntype: {}\ntags: [{}]\nentities: [{ents_str}]\nrelated: [{}]\nstatus: active\ngenerated_by: {GENERATOR}\nsource_sessions: {}\npayload_chars: {payload_chars}\npayload_tokens: {payload_tokens}\ncovered_chars: {covered_chars}\ncovered_tokens: {covered_tokens}\nread_hint: {read_hint}\n---\n\n",
        yaml_quote(title),
        if is_archive { "archive" } else { "synthesis" },
        agents.join(", "),
        related_quoted.join(", "),
        members.len(),
    );

    let full_md = redactor.redact_page(&format!("{head}{body}"));
    let meta = TopicPageMeta {
        slug: slug.to_string(),
        title: title.to_string(),
        file_path: rel_path.to_string(),
        sessions: members.iter().map(|s| s.canonical_id.clone()).collect(),
        related_topics: related.to_vec(),
        payload_chars,
        payload_tokens,
        covered_chars,
        covered_tokens,
        read_hint: read_hint.to_string(),
        is_archive,
    };
    (full_md, meta)
}

fn raw_field(out: &mut String, key: &str, text: &str) {
    out.push_str(key);
    out.push_str(": ");
    // Ordinary front matter has no JSON escapes or normalized line
    // breaks. Retain the normal encoder for every special character.
    if text.bytes().any(|b| b < b' ' || matches!(b, b'\\' | b'"')) {
        out.push_str(&yaml_quote(text));
    } else {
        out.push('"');
        out.push_str(text);
        out.push('"');
    }
    out.push('\n');
}

/// Append the same preview as clip_str and report truncation in one pass.
fn raw_excerpt(out: &mut String, text: &str, limit: usize) -> bool {
    if text.len() > limit {
        if let Some((at, _)) = text.char_indices().nth(limit) {
            out.push_str(&text[..at]);
            out.push_str("...");
            return true;
        }
    }
    out.push_str(text);
    false
}

fn render_raw_snapshot(s: &CleanSession, redactor: &Redactor) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.raw_chars.clamp(256, 8192) + 640);
    out.push_str("---\n");
    raw_field(&mut out, "id", &s.id);
    raw_field(&mut out, "canonical_id", &s.canonical_id);
    raw_field(&mut out, "agent", &s.agent);
    raw_field(&mut out, "title", &s.title);
    raw_field(&mut out, "cwd", &s.cwd);
    raw_field(&mut out, "start", &format_ymdhms(s.start));
    raw_field(&mut out, "end", &format_ymdhms(s.end));
    write!(
        out,
        "msgs: {}\ntokens: {}\ngenerated_by: {GENERATOR}\n---\n\n# {}\n\n",
        s.msgs, s.tokens, s.title
    )
    .unwrap();

    let mut truncated = s.asst.len() > 3;
    out.push_str("## 用户请求\n\n");
    for (i, prompt) in s.prompts.iter().enumerate() {
        write!(out, "{}. ", i + 1).unwrap();
        truncated |= raw_excerpt(&mut out, prompt, 1000);
        out.push_str("\n\n");
    }
    if !s.conclusions.is_empty() {
        out.push_str("## 抽取结论\n\n");
        for c in &s.conclusions {
            writeln!(out, "- [{}] {}", c.kind, c.text).unwrap();
        }
        out.push('\n');
    }
    if !s.artifacts.is_empty() {
        out.push_str("## 产物与命令\n\n");
        for a in &s.artifacts {
            writeln!(out, "- `{}` `{}`", a.kind, a.value).unwrap();
        }
        out.push('\n');
    }
    if !s.asst.is_empty() {
        out.push_str("## 末段助手摘录\n\n");
        for a in &s.asst[s.asst.len().saturating_sub(3)..] {
            truncated |= raw_excerpt(&mut out, a, 1500);
            out.push_str("\n\n---\n\n");
        }
    }
    if truncated {
        out.push_str("> 此快照最多保留每条请求的前 1,000 个字符和最后 3 条回复的前 1,500 个字符。使用 `engram show <id> --mode full --query <关键词>` 可在 `source_records` 已归档的脱敏正文中定位。\n\n");
    }
    redactor.redact_page(&out)
}

fn render_index(pages: &[TopicPageMeta], edges: &[GraphEdge], n_sessions: usize) -> String {
    let mut out = format!(
        "# Engram 档案总目录\n\n> 生成时间：{} ｜ 引擎：`{GENERATOR}` ｜ 总会话：{n_sessions} ｜ 页面：{}\n\n",
        now_str(),
        pages.len()
    );

    let topics: Vec<&TopicPageMeta> = pages.iter().filter(|p| !p.is_archive).collect();
    let archives: Vec<&TopicPageMeta> = pages.iter().filter(|p| p.is_archive).collect();

    out.push_str("## 主题页（多标签聚类）\n\n");
    out.push_str("| 主题 | 会话数 | 页 Token | 覆盖 Token | 建议读法 | 文件 |\n");
    out.push_str("|---|---|---|---|---|---|\n");
    for p in topics {
        out.push_str(&format!(
            "| {} | {} | {} | {} | `{}` | `{}` |\n",
            md_cell(&p.title),
            p.sessions.len(),
            p.payload_tokens,
            p.covered_tokens,
            p.read_hint,
            p.file_path
        ));
    }

    if !archives.is_empty() {
        out.push_str("\n## 按月归档\n\n");
        for p in archives {
            out.push_str(&format!(
                "- **{}**（{} 个会话，`{}`，{} tok）→ `{}`\n",
                p.title,
                p.sessions.len(),
                p.read_hint,
                p.payload_tokens,
                p.file_path
            ));
        }
    }

    if !edges.is_empty() {
        out.push_str("\n## 高频实体关联（Top 15）\n\n");
        for e in edges.iter().take(15) {
            out.push_str(&format!(
                "- `{}` ↔ `{}` （共现 {} 次）\n",
                e.source, e.target, e.weight
            ));
        }
    }

    out
}

pub fn compute_read_hint(
    cfg: &Config,
    page_tokens: usize,
    covered_tokens: usize,
    n_sessions: usize,
) -> &'static str {
    if page_tokens > cfg.read_hint.max_page_tokens {
        return "grep";
    }
    if n_sessions >= cfg.read_hint.dilute_sessions && page_tokens > cfg.read_hint.dilute_tokens {
        return "either";
    }
    if (covered_tokens as f64) >= (page_tokens as f64) * cfg.read_hint.read_ratio {
        return "page";
    }
    if covered_tokens < page_tokens {
        return "grep";
    }
    "either"
}

/// Multi-label-fair economic gate: deduplicates covered sessions by `canonical_id` and measures
/// median per-page compression (so multi-label overlap neither penalizes nor artificially inflates
/// compression by 3x).
pub fn compute_gate(
    cfg: &Config,
    sessions: &[StoredSession],
    pages: &[TopicPageMeta],
) -> GateState {
    let sess_tokens: Vec<usize> = sessions
        .iter()
        .map(|s| s.tokens)
        .filter(|&t| t > 0)
        .collect();
    let page_tokens_vec: Vec<usize> = pages
        .iter()
        .map(|p| p.payload_tokens)
        .filter(|&t| t > 0)
        .collect();
    let raw_total: usize = sess_tokens.iter().sum();
    let page_total: usize = page_tokens_vec.iter().sum();

    let med_sess = median(&sess_tokens);
    let med_page = median(&page_tokens_vec);
    let compression = if page_total > 0 {
        raw_total as f64 / page_total as f64
    } else {
        0.0
    };

    // Deduplicated per-session coverage & median single-page compression (immune to multi-label inflation).
    let sess_tok_map: HashMap<&str, usize> = sessions
        .iter()
        .map(|s| (s.canonical_id.as_str(), s.tokens))
        .collect();
    let mut covered_unique: HashSet<&str> = HashSet::new();
    let mut per_page_ratios: Vec<f64> = Vec::new();
    for p in pages {
        if p.payload_tokens == 0 {
            continue;
        }
        let mut page_unique_toks = 0usize;
        let mut page_seen: HashSet<&str> = HashSet::new();
        for sid in &p.sessions {
            if page_seen.insert(sid.as_str()) {
                covered_unique.insert(sid.as_str());
                page_unique_toks += sess_tok_map.get(sid.as_str()).copied().unwrap_or(0);
            }
        }
        if page_unique_toks > 0 {
            per_page_ratios.push(page_unique_toks as f64 / p.payload_tokens as f64);
        }
    }
    let unique_covered_total: usize = covered_unique
        .iter()
        .filter_map(|sid| sess_tok_map.get(sid).copied())
        .sum();
    let effective_compression = if !per_page_ratios.is_empty() && unique_covered_total > 0 {
        per_page_ratios.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mid = per_page_ratios.len() / 2;
        if per_page_ratios.len() % 2 == 1 {
            per_page_ratios[mid]
        } else {
            (per_page_ratios[mid - 1] + per_page_ratios[mid]) / 2.0
        }
    } else {
        compression
    };

    let page_payoff = if med_page > 0 {
        med_sess as f64 / med_page as f64
    } else {
        0.0
    };
    let overhead = cfg.gate.overhead_tokens;
    let payoff = if med_page + overhead > 0 {
        (2.0 * med_sess as f64) / ((med_page + overhead) as f64)
    } else {
        0.0
    };

    let mut reasons = Vec::new();
    if sess_tokens.len() < cfg.gate.min_sessions {
        reasons.push(format!(
            "会话只有 {} 个，至少需要 {} 个",
            sess_tokens.len(),
            cfg.gate.min_sessions
        ));
    }
    if effective_compression < cfg.gate.min_compression {
        reasons.push(format!(
            "有效压缩比 {:.1}:1（整体 {:.1}:1），至少需要 {:.0}:1",
            effective_compression, compression, cfg.gate.min_compression
        ));
    }
    if payoff < cfg.gate.min_payoff {
        reasons.push(format!(
            "典型会话 {med_sess} token，替代两次（{}）抵不过一页（{med_page}）+ 说明（{overhead}）",
            med_sess * 2
        ));
    }

    GateState {
        status: if reasons.is_empty() {
            "active".to_string()
        } else {
            "dormant".to_string()
        },
        checked_at: now_str(),
        sessions: sess_tokens.len(),
        pages: page_tokens_vec.len(),
        raw_tokens: raw_total,
        page_tokens: page_total,
        median_session_tokens: med_sess,
        median_page_tokens: med_page,
        compression: (compression * 100.0).round() / 100.0,
        effective_compression: (effective_compression * 100.0).round() / 100.0,
        payoff: (payoff * 100.0).round() / 100.0,
        page_payoff: (page_payoff * 100.0).round() / 100.0,
        overhead_tokens: overhead,
        thresholds: cfg.gate.clone(),
        reason: if reasons.is_empty() {
            "三个条件均满足，已启用".to_string()
        } else {
            reasons.join("；")
        },
    }
}

/// Parse YAML frontmatter keys strictly between opening `---` and closing `---`/`...`.
fn extract_frontmatter_keys(text: &str) -> Option<HashSet<String>> {
    let first_nl = text.find('\n')?;
    if text[..first_nl].trim() != "---" {
        return None;
    }
    let mut keys = HashSet::new();
    let mut offset = first_nl + 1;
    while offset < text.len() {
        let rem = &text[offset..];
        let next_nl = rem.find('\n');
        let line_len = next_nl.map(|i| i + 1).unwrap_or(rem.len());
        let line = rem[..line_len].trim();
        offset += line_len;
        if line == "---" || line == "..." {
            return Some(keys);
        }
        if let Some((k, _)) = line.split_once(':') {
            keys.insert(k.trim().to_string());
        }
    }
    None
}

/// Comprehensive Lint: acquires shared KB lock; audits raw/, wiki/, index.md, _system/graph.json,
/// _system/last_build.json, staging/intent leftovers, DB <-> file reconciliation, AND SQLite tables.
pub fn run_lint(kb_root: &Path) -> Result<LintReport> {
    // Large pools multiply regex scratch buffers and concurrent small reads.
    // Limit only this audit, leaving the caller's pool and build parallelism
    // alone. Honor explicit Rayon settings and custom pools.
    if rayon::current_thread_index().is_none()
        && std::env::var_os("RAYON_NUM_THREADS").is_none()
        && std::env::var_os("RAYON_RS_NUM_CPUS").is_none()
        && thread::available_parallelism().is_ok_and(|n| n.get() > 4)
    {
        if let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(4).build() {
            return pool.install(|| lint_archive(kb_root));
        }
    }
    lint_archive(kb_root)
}

fn lint_archive(kb_root: &Path) -> Result<LintReport> {
    let read_lock = KbReadLock::acquire(kb_root)?;

    let mut files_checked = 0usize;
    let mut db_rows_checked = 0usize;
    let mut leak_count = 0usize;
    let mut structural_errors = 0usize;
    let mut io_errors = 0usize;
    let mut issues = Vec::new();

    let (manifest, manifest_corrupt) = load_manifest(kb_root);
    let managed_wiki_set: HashSet<String> = manifest.wiki_files.iter().cloned().collect();
    if manifest_corrupt {
        structural_errors += 1;
        issues.push(LintIssue {
            file: "_system/manifest.json".to_string(),
            severity: "error".to_string(),
            message: "manifest.json 损坏（请运行 engram build 修复）".to_string(),
        });
    }

    // Check crash/staging residue markers
    for residue in [
        "_system/build.intent",
        "_system/engram.db.staging",
        "_system/staging",
    ] {
        if kb_root.join(residue).exists() {
            structural_errors += 1;
            issues.push(LintIssue {
                file: residue.to_string(),
                severity: "error".to_string(),
                message: "检测到未完成构建残留（请运行 engram build 触发自动修复）".to_string(),
            });
        }
    }

    // 1. Scan raw/ Markdown files
    let mut raw_on_disk: HashSet<String> = HashSet::new();
    let raw_dir = kb_root.join("raw");
    if raw_dir.is_dir() {
        // Drain ordered batches so parallel reads and scans cannot reorder
        // traversal errors, unreadable files or credential findings.
        let mut scan = |entries: &mut Vec<Result<walkdir::DirEntry, walkdir::Error>>| {
            let results: Vec<Result<_, walkdir::Error>> = entries
                .par_drain(..)
                .map(|entry| {
                    let path = entry?.into_path();
                    let hits = fs::read_to_string(&path).map(|text| Redactor::scan(&text));
                    Ok((path, hits))
                })
                .collect();
            for result in results {
                let (p, hits) = match result {
                    Ok(item) => item,
                    Err(e) => {
                        io_errors += 1;
                        issues.push(LintIssue {
                            file: "raw/".to_string(),
                            severity: "io_error".to_string(),
                            message: format!("遍历失败: {e}"),
                        });
                        continue;
                    }
                };
                files_checked += 1;
                let rel = p
                    .strip_prefix(kb_root)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                raw_on_disk.insert(rel.clone());
                match hits {
                    Err(e) => {
                        io_errors += 1;
                        issues.push(LintIssue {
                            file: rel,
                            severity: "io_error".to_string(),
                            message: format!("读取失败: {e}"),
                        });
                    }
                    Ok(hits) => {
                        if !hits.is_empty() {
                            leak_count += hits.len();
                            issues.push(LintIssue {
                                file: rel,
                                severity: "leak".to_string(),
                                message: format!("疑似凭据类别: {}", hits.join(", ")),
                            });
                        }
                    }
                }
            }
        };
        let mut batch = Vec::new();
        let mut bytes = 0;
        for item in WalkDir::new(&raw_dir) {
            let mut size = 0;
            if let Ok(entry) = &item {
                if !entry.file_type().is_file()
                    || !entry
                        .path()
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("md"))
                {
                    continue;
                }
                // Unknown or large files still go through the original read,
                // on their own. Metadata is only used for scheduling.
                size = entry.metadata().map_or(u64::MAX, |m| m.len());
            }
            if !batch.is_empty()
                && (batch.len() == 64 || size > (2 * 1024 * 1024u64).saturating_sub(bytes))
            {
                scan(&mut batch);
                bytes = 0;
            }
            batch.push(item);
            bytes += size;
        }
        scan(&mut batch);
    }

    // 2. Scan wiki/ Markdown files (check leaks on ALL files; check structure ONLY on managed pages!)
    let wiki_dir = kb_root.join("wiki");
    if wiki_dir.is_dir() {
        for entry_res in WalkDir::new(&wiki_dir) {
            let entry = match entry_res {
                Ok(e) => e,
                Err(e) => {
                    io_errors += 1;
                    issues.push(LintIssue {
                        file: "wiki/".to_string(),
                        severity: "io_error".to_string(),
                        message: format!("遍历失败: {e}"),
                    });
                    continue;
                }
            };
            let p = entry.path();
            if entry.file_type().is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("md"))
                    .unwrap_or(false)
            {
                files_checked += 1;
                let rel = p
                    .strip_prefix(kb_root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/");
                match fs::read_to_string(p) {
                    Err(e) => {
                        io_errors += 1;
                        issues.push(LintIssue {
                            file: rel,
                            severity: "io_error".to_string(),
                            message: format!("读取失败: {e}"),
                        });
                    }
                    Ok(text) => {
                        let hits = Redactor::scan(&text);
                        if !hits.is_empty() {
                            leak_count += hits.len();
                            issues.push(LintIssue {
                                file: rel.clone(),
                                severity: "leak".to_string(),
                                message: format!("疑似凭据类别: {}", hits.join(", ")),
                            });
                        }
                        let is_managed =
                            managed_wiki_set.is_empty() || managed_wiki_set.contains(&rel);
                        if is_managed {
                            let mut probs = Vec::new();
                            match extract_frontmatter_keys(&text) {
                                None => probs.push("YAML frontmatter 缺失或未闭合"),
                                Some(keys) => {
                                    for req in ["title", "date", "type", "status", "read_hint"] {
                                        if !keys.contains(req) {
                                            probs.push("缺少必需 YAML 字段");
                                            break;
                                        }
                                    }
                                }
                            }
                            if !text.contains("## 更新日志") {
                                probs.push("缺少更新日志章节");
                            }
                            if !probs.is_empty() {
                                structural_errors += 1;
                                issues.push(LintIssue {
                                    file: rel,
                                    severity: "error".to_string(),
                                    message: probs.join("；"),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Check generated files and the independent manual workspace settings.
    const WORKSPACES: &str = "_system/workspaces.json";
    const INBOX: &str = "_system/inbox.json";
    const FEEDBACK: &str = crate::feedback::FILE;
    const PRIVACY: &str = crate::privacy::FILE;
    const MEMORY: &str = "_system/memory.json";
    const CHECKPOINTS: &str = "_system/inbox-checkpoints.json";
    for rel in [
        "index.md",
        "_system/graph.json",
        "_system/last_build.json",
        WORKSPACES,
        INBOX,
        CHECKPOINTS,
        MEMORY,
        PRIVACY,
        FEEDBACK,
    ] {
        let p = kb_root.join(rel);
        if matches!(
            rel,
            WORKSPACES | INBOX | CHECKPOINTS | MEMORY | PRIVACY | FEEDBACK
        ) && fs::symlink_metadata(&p).is_ok_and(|m| !m.is_file())
        {
            structural_errors += 1;
            issues.push(LintIssue {
                file: rel.to_string(),
                severity: "error".to_string(),
                message: format!("{rel} 必须是普通文件"),
            });
            continue;
        }
        if p.exists() {
            files_checked += 1;
            match fs::read_to_string(&p) {
                Err(e) => {
                    io_errors += 1;
                    issues.push(LintIssue {
                        file: rel.to_string(),
                        severity: "io_error".to_string(),
                        message: format!("读取失败: {e}"),
                    });
                }
                Ok(text) => {
                    if matches!(rel, INBOX | CHECKPOINTS | MEMORY | PRIVACY | FEEDBACK) {
                        let (name, validation) = if rel == FEEDBACK {
                            (
                                "召回反馈",
                                crate::feedback::Totals::parse(text.as_bytes()).map(|_| ()),
                            )
                        } else if rel == PRIVACY {
                            (
                                "隐私规则",
                                crate::privacy::Policy::parse(text.as_bytes()).map(|_| ()),
                            )
                        } else if rel == MEMORY {
                            (
                                "长期记忆",
                                crate::memory::review(text.as_bytes())
                                    .map(|review| issues.extend(review)),
                            )
                        } else if rel == INBOX {
                            ("个人标记", crate::recall::validate_marks(text.as_bytes()))
                        } else {
                            (
                                "待办检查点",
                                crate::recall::validate_checkpoints(text.as_bytes()),
                            )
                        };
                        if let Err(err) = validation {
                            structural_errors += 1;
                            issues.push(LintIssue {
                                file: rel.to_string(),
                                severity: "error".to_string(),
                                message: format!("{name}文件无效，请检查或从备份恢复。{err}"),
                            });
                        }
                    }
                    if rel == WORKSPACES {
                        if let Err(err) = crate::bindings::Bindings::parse(text.as_bytes()) {
                            structural_errors += 1;
                            issues.push(LintIssue {
                                file: rel.to_string(),
                                severity: "error".to_string(),
                                message: format!("项目绑定文件无效，请检查或从备份恢复。{err}"),
                            });
                        }
                    }
                    let hits = Redactor::scan(&text);
                    if !hits.is_empty() {
                        leak_count += hits.len();
                        issues.push(LintIssue {
                            file: rel.to_string(),
                            severity: "leak".to_string(),
                            message: format!("疑似凭据类别: {}", hits.join(", ")),
                        });
                    }
                }
            }
        }
    }

    let db_path = kb_root.join("_system").join("engram.db");
    let bak_path = kb_root.join("_system").join("engram.db.bak");
    let mut reported_missing_wiki: HashSet<String> = HashSet::new();
    for w in &manifest.wiki_files {
        if !is_safe_manifest_rel_path(w) {
            structural_errors += 1;
            issues.push(LintIssue {
                file: w.clone(),
                severity: "error".to_string(),
                message: "manifest.wiki_files 中存在非法路径".to_string(),
            });
        } else if !kb_root.join(w).exists() {
            structural_errors += 1;
            reported_missing_wiki.insert(w.clone());
            issues.push(LintIssue {
                file: w.clone(),
                severity: "error".to_string(),
                message: "manifest 引用的 wiki 页面缺失（请运行 engram build 修复）".to_string(),
            });
        }
    }

    // 4. Scan SQLite tables + check `build_in_progress` + reconcile DB raw/wiki/gate/index paths against disk
    let has_any_kb_artifact = db_path.exists()
        || !raw_on_disk.is_empty()
        || !manifest.raw_files.is_empty()
        || !manifest.wiki_files.is_empty()
        || kb_root.join("_system").join("manifest.json").exists()
        || kb_root.join("_system").join("gate.json").exists()
        || kb_root.join("_system").join("last_build.json").exists()
        || kb_root.join("index.md").exists();
    if !db_path.exists() && has_any_kb_artifact {
        structural_errors += 1;
        issues.push(LintIssue {
            file: "_system/engram.db".to_string(),
            severity: "error".to_string(),
            message: "知识库元数据/文件存在但主数据库缺失（请运行 engram build 重建）".to_string(),
        });
    }
    if db_path.exists() {
        let db = Database::open_snapshot(kb_root, &read_lock)?;
        if crate::privacy::Policy::load(kb_root)
            .and_then(|p| p.verify(&db))
            .is_err()
        {
            structural_errors += 1;
            issues.push(LintIssue {
                file: PRIVACY.into(),
                severity: "error".into(),
                message: "隐私规则与当前索引不一致，请恢复匹配的备份。".into(),
            });
        }
        if db.get_meta("build_in_progress")?.as_deref() == Some("1") {
            structural_errors += 1;
            issues.push(LintIssue {
                file: "_system/engram.db".to_string(),
                severity: "error".to_string(),
                message: "meta.build_in_progress=1（上次构建异常中断，请运行 engram build 修复）"
                    .to_string(),
            });
        }
        let (rows_n, db_leaks) = db.scan_db_for_leaks()?;
        db_rows_checked = rows_n;
        for (loc, cats) in db_leaks {
            leak_count += cats.len();
            issues.push(LintIssue {
                file: loc,
                severity: "leak".to_string(),
                message: format!("疑似凭据类别: {}", cats.join(", ")),
            });
        }
        // Check gate.json validity
        let gate_p = kb_root.join("_system").join("gate.json");
        let gate_valid = fs::read_to_string(&gate_p)
            .ok()
            .and_then(|s| serde_json::from_str::<GateState>(&s).ok())
            .is_some();
        if !gate_valid {
            structural_errors += 1;
            issues.push(LintIssue {
                file: "_system/gate.json".to_string(),
                severity: "error".to_string(),
                message: "gate.json 缺失或损坏（请运行 engram build 修复）".to_string(),
            });
        }
        // Reconcile DB sessions <-> raw/ files on disk
        let mut db_sessions = Vec::new();
        db.visit_all_sessions(&mut |s| db_sessions.push((s.canonical_id, s.raw_md_path)))?;
        if (!db_sessions.is_empty() || !manifest.wiki_files.is_empty())
            && !kb_root.join("index.md").exists()
        {
            structural_errors += 1;
            issues.push(LintIssue {
                file: "index.md".to_string(),
                severity: "error".to_string(),
                message: "知识库 index.md 缺失（请运行 engram build 修复）".to_string(),
            });
        }
        let mut expected_raw = HashSet::with_capacity(db_sessions.len());
        for (id, path) in db_sessions {
            if !kb_root.join(&path).exists() {
                structural_errors += 1;
                issues.push(LintIssue {
                    file: path.clone(),
                    severity: "error".to_string(),
                    message: format!("DB 会话 {id} 引用的 raw 文件缺失"),
                });
            }
            expected_raw.insert(path);
        }
        for orphan in raw_on_disk.difference(&expected_raw) {
            structural_errors += 1;
            issues.push(LintIssue {
                file: orphan.clone(),
                severity: "error".to_string(),
                message: "raw/ 下存在未被 DB 引用的孤儿快照".to_string(),
            });
        }
        for t in db.load_topics(true)? {
            if !reported_missing_wiki.contains(&t.file_path) && !kb_root.join(&t.file_path).exists()
            {
                structural_errors += 1;
                reported_missing_wiki.insert(t.file_path.clone());
                issues.push(LintIssue {
                    file: t.file_path.clone(),
                    severity: "error".to_string(),
                    message: format!(
                        "DB 页面 {} 引用的 wiki 文件缺失（请运行 engram build 修复）",
                        t.slug
                    ),
                });
            }
        }
    }

    // 5. Audit `_system/engram.db.bak` if present (never emit plaintext values!)
    if bak_path.exists() {
        if let Ok(bak_db) = Database::open_readonly_at_path(&bak_path) {
            if let Ok((bak_rows, bak_leaks)) = bak_db.scan_db_for_leaks() {
                db_rows_checked += bak_rows;
                for (loc, cats) in bak_leaks {
                    leak_count += cats.len();
                    issues.push(LintIssue {
                        file: format!("_system/engram.db.bak ({loc})"),
                        severity: "leak".to_string(),
                        message: format!(
                            "旧备份中存在疑似凭据/明文缓存（建议确认无需回滚后清理备份）: {}",
                            cats.join(", ")
                        ),
                    });
                }
            }
        }
    }

    Ok(LintReport {
        files_checked,
        db_rows_checked,
        leak_count,
        structural_errors,
        io_errors,
        issues,
    })
}

fn median(xs: &[usize]) -> usize {
    if xs.is_empty() {
        return 0;
    }
    let mut v = xs.to_vec();
    v.sort_unstable();
    let m = v.len() / 2;
    if v.len() % 2 == 1 {
        v[m]
    } else {
        (v[m - 1] + v[m]) / 2
    }
}

pub fn slugify(s: &str) -> String {
    let a = SLUG_BAD_RE.replace_all(s.trim(), "-");
    let b = MULTI_DASH_RE.replace_all(&a, "-");
    let trimmed = b.trim_matches('-');
    let base = if trimmed.is_empty() {
        "untitled".to_string()
    } else {
        trimmed.chars().take(48).collect::<String>()
    };
    let low = base.to_ascii_lowercase();
    if WINDOWS_RESERVED_NAMES.contains(&low.as_str()) {
        format!("t-{base}")
    } else {
        base
    }
}

fn unique_slug(base: &str, used: &mut HashSet<String>) -> String {
    let s = slugify(base);
    let low = s.to_lowercase();
    if used.insert(low) {
        return s;
    }
    for i in 2..999 {
        let cand = format!("{s}-{i}");
        if used.insert(cand.to_lowercase()) {
            return cand;
        }
    }
    s
}

pub fn format_ymd(ts: f64) -> String {
    Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "1970-01-01".to_string())
}

pub fn format_ym(ts: f64) -> String {
    Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|dt| dt.format("%Y-%m").to_string())
        .unwrap_or_else(|| "1970-01".to_string())
}

pub fn format_ymdhms(ts: f64) -> String {
    Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "1970-01-01 00:00".to_string())
}

pub fn now_str() -> String {
    Local::now().format("%Y-%m-%d %H:%M").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_archive_writes_clean_up_on_failure_and_keep_private_permissions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("blocked");
        fs::create_dir(&path)?;
        assert!(atomic_write_durable(&path, "synthetic").is_err());
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        fs::remove_dir(&path)?;
        atomic_write(&path, "ok")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata()?.permissions().mode() & 0o077, 0);
        }
        Ok(())
    }

    #[test]
    fn escaped_secret_probe_matches_the_ordered_replacements() {
        fn verify(line: &str) {
            let expected = line
                .replace("\\\"", "\"")
                .replace("\\n", "\n")
                .replace("\\t", "\t")
                .replace("\\\\", "\\");
            assert_eq!(unescape_json_escapes(line), expected, "{line:?}");
        }
        // Include runs followed by unknown escapes, adjacent runs, Unicode,
        // and trailing backslashes. Some pairs deliberately overlap.
        for n in 0..=128 {
            let run = "\\".repeat(n);
            for suffix in ["", "n", "t", "\"", "u1234", "r", "中", "🙂"] {
                verify(&format!("中{run}{suffix}{run}n\\t{run}"));
            }
        }
        for code in 0..6_usize.pow(5) {
            let mut code = code;
            let mut line = String::new();
            for _ in 0..5 {
                line.push(['\\', '"', 'n', 't', 'r', '中'][code % 6]);
                code /= 6;
            }
            verify(&line);
        }
    }

    #[test]
    fn snapshot_fields_and_clipped_previews_keep_original_bytes() {
        for field in [
            "",
            "plain",
            "标题：\u{feff}\t尾部",
            "quote:\" and \\",
            "A\nB\r\nC",
            "\0\u{1f}中",
            "\u{2028}😊",
        ] {
            let mut raw = String::new();
            raw_field(&mut raw, "title", field);
            assert_eq!(raw, format!("title: {}\n", yaml_quote(field)));
        }
        for limit in [0, 1, 1000, 1500] {
            for pattern in ["a", "三", "🙂", "e\u{301}"] {
                for size in [limit, limit + 1, 2000] {
                    let message = pattern.repeat(size);
                    let mut text = String::from("prefix");
                    let clipped = raw_excerpt(&mut text, &message, limit);
                    assert_eq!(clipped, message.chars().count() > limit);
                    assert_eq!(text, format!("prefix{}", clip_str(&message, limit)));
                }
            }
        }
    }

    #[test]
    fn monthly_inventory_matches_individual_path_checks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut files = Vec::new();
        for month in ["2025-02", "2025-03"] {
            fs::create_dir_all(root.join("raw").join(month))?;
            for i in 0..80 {
                let file = format!("raw/{month}/会话-{i}.md");
                fs::write(root.join(&file), "a")?;
                files.push(file);
            }
        }
        let compare = |files: &[String], expected| {
            let individual = files
                .iter()
                .any(|s| is_safe_manifest_rel_path(s) && !root.join(s).exists());
            assert_eq!(individual, expected);
            assert_eq!(missing_raw_snapshots(root, files), individual);
        };
        compare(&files, false);
        let path = root.join(&files[24]);
        fs::remove_file(&path)?;
        compare(&files, true);
        fs::write(root.join("raw/2025-02/manual.md"), "manual")?;
        compare(&files, true);
        fs::create_dir(&path)?;
        compare(&files, false);
        fs::remove_dir(&path)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("会话-23.md", &path)?;
            compare(&files, false);
            fs::remove_file(&path)?;
            std::os::unix::fs::symlink("absent.md", &path)?;
            compare(&files, true);
            fs::remove_file(&path)?;
        }
        fs::write(&path, "a")?;
        files.extend([
            "raw/../../missing".into(),
            "/unsafe".into(),
            files[0].clone(),
        ]);
        compare(&files, false);
        files.reverse();
        compare(&files, false);
        files.push("raw/2025-02/nested/missing.md".into());
        compare(&files, true);
        Ok(())
    }

    #[test]
    fn view_rows_validate_previews_but_do_not_collect_them() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Database::open(dir.path())?;
        db.conn.execute_batch(
            r#"INSERT INTO sessions VALUES
             (1,'z','id1','a','Title','user','/demo',0,1.25,3,4,1,
              'file1','z.md','["q"]','["one\nline","\ud83d\ude00"]','[]','[]','[]','[]','[]','key'),
             (2,'a','id2','a','Title','user','/demo',0,1.25,1,1,1,
              'file2','a.md','[]','[]','[]','[]','[]','[]','[]','key');"#,
        )?;
        let mut full = db.load_all_sessions()?;
        assert_eq!(full[0].canonical_id, "a");
        assert_eq!(full[1].asst_tail, ["one\nline", "😀"]);
        full[1].asst_tail.clear();
        assert_eq!(view_sessions(&db)?, full);
        for bad in [r#"["ok",false]"#, "[{}]", r#"["\uD800"]"#, "[]x", "null"] {
            db.conn.execute(
                "UPDATE sessions SET asst_tail_json = ?1 WHERE doc_id = 1",
                [bad],
            )?;
            let full = db.load_all_sessions().unwrap_err();
            assert_eq!(
                view_sessions(&db).unwrap_err().to_string(),
                full.to_string()
            );
        }
        Ok(())
    }

    #[test]
    fn graph_comparison_ignores_only_time_and_object_order() -> Result<()> {
        let graph = EntityGraph {
            built_at: "new".into(),
            nodes: HashMap::from([("Alpha".into(), 3), ("Beta".into(), 2)]),
            edges: vec![GraphEdge {
                source: "Alpha".into(),
                target: "Beta".into(),
                weight: 2,
                sessions: vec!["a".into(), "b".into()],
            }],
        };
        let mut value = serde_json::to_value(&graph)?;
        value["built_at"] = "old".into();
        assert!(graph_unchanged(&value.to_string(), &graph)?);
        for (path, replacement) in [
            ("/nodes/Beta", serde_json::json!(2.0)),
            ("/edges/0/sessions", serde_json::json!(["b", "a"])),
            ("/edges/0/weight", serde_json::json!(3)),
            ("/edges/0/source", serde_json::json!("ALPHA")),
        ] {
            let mut altered = value.clone();
            *altered.pointer_mut(path).unwrap() = replacement;
            assert!(!graph_unchanged(&altered.to_string(), &graph)?);
        }
        value["extra"] = true.into();
        assert!(!graph_unchanged(&value.to_string(), &graph)?);
        assert!(!graph_unchanged("{", &graph)?);
        Ok(())
    }

    #[test]
    fn topic_votes_coalesce_case_variants_without_counting_a_session_twice() {
        let mut cfg = Config::default();
        cfg.clustering.max_topics = 2;
        cfg.clustering.max_topics_per_session = 1;
        let ids = ["a", "b", "c", "d", "e"];
        let sessions = ids.map(|canonical_id| TopicInput {
            end: 0.,
            canonical_id,
            content_hash: "hash",
            title: "",
            prompts: std::borrow::Cow::Borrowed(&[]),
        });
        let terms = |title: &[&str], prompt: &str, n| CachedClusterTerms {
            content_hash: "hash".into(),
            tok_fp: cfg.tokenizer_fingerprint(),
            title_terms: title.iter().map(|t| (t.to_string(), 1)).collect(),
            prompt_terms: HashMap::from([(prompt.to_owned(), n)]),
        };
        let cache = HashMap::from([
            ("a".into(), terms(&["Alpha", "ALPHA", "gamma"], "alpha", 3)),
            ("b".into(), terms(&["alpha", "Gamma"], "ALPHA", 3)),
            ("c".into(), terms(&["BRAVO"], "bravo", 1)),
            ("d".into(), terms(&["BRAVO"], "bravo", 1)),
            ("e".into(), terms(&["EXTRA", "Extra"], "extra", 20)),
        ]);
        let plan = plan_topics(&cfg, &sessions, &Tokenizer::new(&[], &[]), cache);
        assert!(plan.new_term_upserts.is_empty());
        // All three eligible terms tie. Select by lowercase key, then
        // break equal spelling votes by the original spelling.
        assert_eq!(plan.final_topics, ["ALPHA", "BRAVO"]);
        assert_eq!(plan.topic_to_sessions["ALPHA"], ["a", "b"]);
        assert_eq!(plan.topic_to_sessions["BRAVO"], ["c", "d"]);
        assert_eq!(plan.session_to_entities["a"], ["ALPHA", "Gamma"]);
        assert_eq!(plan.leftovers, ["e"]);
    }

    #[cfg(unix)]
    #[test]
    fn retired_month_must_not_delete_an_external_snapshot() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let kb = tmp.path().join("kb");
        let outside = tmp.path().join("original");
        fs::create_dir_all(kb.join("raw"))?;
        fs::create_dir(&outside)?;
        fs::write(outside.join("s.md"), "retained")?;
        std::os::unix::fs::symlink(&outside, kb.join("raw/2026-10"))?;
        assert!(remove_managed_file(&kb, "raw/2026-10/s.md").is_err());
        assert_eq!(fs::read_to_string(outside.join("s.md"))?, "retained");
        assert!(remove_managed_file(&kb, "raw/missing/s.md").is_ok());
        Ok(())
    }

    #[test]
    fn private_backup_cannot_pass_a_failed_snapshot_check() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        drop(Database::open(root)?);
        let db = root.join("_system/engram.db");
        let live_backup = root.join("_system/engram.db.bak");
        let stage = root.join("_system/staging/_system");
        fs::create_dir_all(&stage)?;
        fs::write(&live_backup, "last good backup")?;
        let rel = "raw/2026-11/s.md";
        let expected = b"first";
        let retained = RetainedSnapshots::from([(
            rel.to_owned(),
            (expected.len(), Sha256::digest(expected).into()),
        )]);
        fs::create_dir_all(root.join("raw/2026-11"))?;
        fs::write(root.join(rel), "other")?;
        let error = prepare_backup(root, &retained, &db, &stage.join("first"), false)
            .expect_err("a stale retained snapshot must prevent publication");
        assert!(error.to_string().contains("snapshot changed"));
        assert_eq!(fs::read_to_string(&live_backup)?, "last good backup");
        fs::write(root.join(rel), expected)?;
        assert!(!prepare_backup(
            root,
            &retained,
            &db,
            &stage.join("second"),
            false
        )?);
        assert!(stage.join("second").is_file());
        assert_eq!(fs::read_to_string(&live_backup)?, "last good backup");
        // An error from either side of the join must stop publication.
        assert!(prepare_backup(root, &retained, &db, &live_backup, false).is_err());
        assert_eq!(fs::read_to_string(&live_backup)?, "last good backup");
        Ok(())
    }

    #[test]
    fn retained_snapshot_is_rechecked_before_publication() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let rel = "raw/2026-11/s.md";
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap())?;
        let original = b"complete";
        let retained = RetainedSnapshots::from([(
            rel.to_owned(),
            (original.len(), Sha256::digest(original).into()),
        )]);
        fs::write(&path, original)?;
        check_retained_snapshots(root, &retained)?;
        #[cfg(unix)]
        {
            let alias = root.join("previous-generation.md");
            fs::hard_link(&path, &alias)?;
            assert!(check_retained_snapshots(root, &retained).is_err());
            fs::remove_file(alias)?;
        }
        for content in ["completE", "complete!", "in"] {
            fs::write(&path, content)?;
            assert!(check_retained_snapshots(root, &retained).is_err());
        }
        fs::remove_file(&path)?;
        assert!(check_retained_snapshots(root, &retained).is_err());
        #[cfg(unix)]
        {
            let external = root.join("other");
            fs::write(&external, original)?;
            std::os::unix::fs::symlink(external, path)?;
            assert!(check_retained_snapshots(root, &retained).is_err());
        }
        Ok(())
    }

    #[test]
    fn preflight_new_month_requires_every_regular_file() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let kb = tmp.path();
        let stage = kb.join("_system/staging");
        let month = stage.join("raw/2026-11");
        fs::create_dir_all(&month)?;
        fs::create_dir_all(kb.join("raw"))?;
        let files: Vec<_> = (0..128).map(|i| format!("raw/2026-11/{i}.md")).collect();
        let paths: Vec<_> = files.iter().map(String::as_str).collect();
        for rel in &paths {
            fs::write(stage.join(rel), rel)?;
        }
        check_staged_files(kb, &stage, &paths)?;
        // An extra name must not mask a missing entry, a directory or a link.
        fs::write(month.join("unmanaged"), "retain")?;
        let absent = stage.join(paths[107]);
        fs::remove_file(&absent)?;
        assert!(check_staged_files(kb, &stage, &paths).is_err());
        fs::remove_file(month.join("unmanaged"))?;
        assert!(check_staged_files(kb, &stage, &paths).is_err());
        fs::create_dir(&absent)?;
        assert!(check_staged_files(kb, &stage, &paths).is_err());
        fs::remove_dir(&absent)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(stage.join(paths[0]), &absent)?;
            assert!(check_staged_files(kb, &stage, &paths).is_err());
            fs::remove_file(&absent)?;
        }
        fs::write(absent, "restored")?;
        check_staged_files(kb, &stage, &paths)?;
        fs::write(month.join("unmanaged"), "retain")?;
        publish_staged_files(kb, &stage, &paths)?;
        assert!(!kb.join("raw/2026-11/unmanaged").exists());
        assert_eq!(fs::read_to_string(kb.join(paths[107]))?, "restored");
        Ok(())
    }

    #[test]
    fn staged_months_only_move_the_managed_snapshots() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let kb = tmp.path();
        let stage = kb.join("_system/staging");
        fs::create_dir_all(kb.join("raw/old"))?;
        fs::write(kb.join("raw/old/manual"), "keep")?;
        fs::write(kb.join("raw/old/a"), "previous")?;
        let files = [
            "raw/new/a",
            "raw/new/b",
            "raw/old/a",
            "raw/old/b",
            "raw/extra/a",
            "raw/extra/b",
        ];
        for rel in files {
            let path = stage.join(rel);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, rel)?;
            check_promotion_target(kb, rel)?;
        }
        fs::write(stage.join("raw/extra/unexpected"), "not managed")?;
        publish_staged_files(kb, &stage, &files)?;
        for rel in files {
            assert_eq!(fs::read_to_string(kb.join(rel))?, rel);
        }
        assert!(!stage.join("raw/new").exists());
        assert!(stage.join("raw/old").is_dir());
        assert_eq!(fs::read_to_string(kb.join("raw/old/manual"))?, "keep");
        assert!(!kb.join("raw/extra/unexpected").exists());
        assert!(stage.join("raw/extra/unexpected").is_file());
        Ok(())
    }

    #[test]
    fn fresh_rollout_observes_invalid_utf8_before_filtering_and_counts_raw_bytes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-lossy.jsonl");
        let bytes = concat!(
            r#"{"type":"session_meta","payload":{"id":"lossy"}}"#,
            "\n",
            r#"{"type":"tool_result","message":"? password=SampleOnly42!"}"#,
            "\r\n",
            r#"{"type":"response_item","timestamp":1765000010,"payload":{"type":"message","role":"user","content":"check"}}"#,
            "\n",
        );
        let mut raw = bytes.as_bytes().to_vec();
        raw[bytes.find('?').unwrap()] = 0xff;
        fs::write(&path, &raw)?;
        let mut collector = Redactor::new();
        let Some(ScannedInput::Rollout(input)) =
            scan_file_for_secrets(&path, &mut collector, true, None, true)?
        else {
            panic!("missing first-pass input");
        };
        let cursor = input?.cursor.expect("line-terminated rollout");
        assert_eq!(cursor.offset, raw.len() as u64);
        assert_eq!(cursor.prefix_sha256, hex::encode(Sha256::digest(&raw)));
        assert_eq!(collector.redact("SampleOnly42!"), "***");
        Ok(())
    }

    #[test]
    fn new_short_rollouts_match_the_two_pass_scan_at_the_replay_boundary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("rollout-single.jsonl");
        let meta =
            r#"{"type":"session_meta","timestamp":1765000000,"payload":{"session_id":"short"}}"#;
        let user = r#"{"type":"response_item","timestamp":1765000010,"payload":{"type":"message","role":"user","content":"查看内容 📚"}}"#;
        let ignored = r#"{"type":"tool_result","message":"API_KEY=sk-bench1234567890abcdef"}"#;
        let full = format!("{meta}\r\n{ignored}\n{user}\n");
        let mut cases = vec![
            full.clone(),
            full.trim_end().to_owned(),
            format!("{full}{{bad-json\n"),
            format!("{meta}\n{ignored}\n"),
            r#"{"type":"session_meta","payload":{"source":"subagent","id":"sub"}}"#.to_owned(),
            "{broken".to_owned(),
            String::new(),
        ];
        let bound = scan::MIN_BYTES as usize;
        for n in [bound - 1, bound, bound + 1] {
            cases.push(format!(
                "{}{}\n",
                full.trim_end(),
                " ".repeat(n - full.len())
            ));
        }
        for text in cases {
            fs::write(&path, &text)?;
            let mut reference = Redactor::new();
            let Some(ScannedInput::Snapshot(snapshot)) =
                scan_file_for_secrets(&path, &mut reference, true, None, false)?
            else {
                panic!("missing two-pass snapshot")
            };
            let expected = adapters::parse_codex_log(&path, None, Some(&snapshot.cursor));
            let mut current = Redactor::new();
            let actual = match scan_file_for_secrets(&path, &mut current, true, None, true)? {
                Some(ScannedInput::Rollout(result)) if text.len() < bound => result,
                Some(ScannedInput::Snapshot(log)) if text.len() >= bound => {
                    assert_eq!(log.cursor.prefix_sha256, snapshot.cursor.prefix_sha256);
                    assert!(log.plan.is_some());
                    adapters::parse_codex_log(&path, None, Some(&log.cursor))
                }
                _ => panic!("incorrect scan path at {} bytes", text.len()),
            };
            if text.contains(ignored) {
                assert!(
                    current.has_secrets(),
                    "tool event ignored before collecting context"
                );
            }
            assert_eq!(
                current.context_fingerprint(),
                reference.context_fingerprint()
            );
            match (actual, expected) {
                (Ok(a), Ok(b)) => {
                    let cursor =
                        |s: ParsedSource| (s.reused, s.cursor.map(|c| (c.offset, c.prefix_sha256)));
                    assert_eq!(format!("{:?}", a.outcome), format!("{:?}", b.outcome));
                    assert_eq!(cursor(a), cursor(b));
                }
                (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
                _ => panic!("parse outcome changed at {} bytes", text.len()),
            }
        }
        Ok(())
    }

    #[test]
    fn codex_log_reads_the_scanned_prefix_despite_live_appends_but_rejects_rewrites() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("rollout-live.jsonl");
        let original=concat!(
            "{\"type\":\"session_meta\",\"timestamp\":1765000000,\"payload\":{\"session_id\":\"live\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"before\"}}\n"
        );
        let appended="{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"later\"}}\n";
        fs::write(&path, original).unwrap();
        let Some(ScannedInput::Snapshot(log)) =
            scan_file_for_secrets(&path, &mut Redactor::new(), true, None, false).unwrap()
        else {
            panic!("missing scan snapshot");
        };
        let snapshot = log.cursor;
        fs::write(&path, format!("{original}{appended}")).unwrap();
        let parsed = adapters::parse_codex_log(&path, None, Some(&snapshot)).unwrap();
        let ParseOutcome::Sessions(records) = parsed.outcome else {
            panic!("lost session")
        };
        assert_eq!(records[0].prompts, ["before"]);
        assert!(records[0].asst.is_empty());
        assert_eq!(parsed.cursor.unwrap().offset, original.len() as u64);
        assert_eq!(
            adapters::parse_codex(&path).unwrap().unwrap().asst,
            ["later"]
        );
        fs::write(
            &path,
            format!("{}{appended}", original.replace("before", "edited")),
        )
        .unwrap();
        assert!(adapters::parse_codex_log(&path, None, Some(&snapshot)).is_err());
        fs::write(&path, "short").unwrap();
        assert!(adapters::parse_codex_log(&path, None, Some(&snapshot)).is_err());
    }
}
