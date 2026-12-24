use crate::adapters::{self, DiscoveredSource, ParseOutcome, ParsedSource};
use crate::config::{Config, INDEX_RULES_VERSION};
use crate::db::{
    clip_str, CachedClusterTerms, CachedFileMeta, Database, DirtyFileUpdate, SchemaState,
    SessionTagUpdate, SourceRecordRow, StoredSession,
};
use crate::extract::{clean_text, est_tokens, extract_artifacts, extract_turn_conclusions};
use crate::model::{
    BuildSummary, CleanSession, EntityGraph, GateState, GraphEdge, JsonlCursor, LintIssue,
    LintReport, RawSession, Role, TopicPageMeta,
};

type SessionUpsertEntry = (CleanSession, String, Vec<String>);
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
use std::io::Write;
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
    {
        let mut f = File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        if sync {
            f.sync_all()?;
        }
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Fast atomic write (temp + rename) for regenerable markdown snapshots/wiki pages.
fn atomic_write(path: &Path, content: &str) -> Result<()> {
    atomic_write_impl(path, content, false)
}

fn atomic_write_if_changed(path: &Path, content: &str) -> Result<()> {
    if fs::read_to_string(path).ok().as_deref() == Some(content) {
        return Ok(());
    }
    atomic_write(path, content)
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

fn normalize_graph_for_diff(json_str: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(json_str) {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.remove("built_at");
            }
            serde_json::to_string(&v).unwrap_or_else(|_| json_str.to_string())
        }
        Err(_) => json_str.to_string(),
    }
}

/// Durable fsync'd atomic write for critical state/metadata files (`manifest.json`, `gate.json`, `build.intent`).
pub(crate) fn atomic_write_durable(path: &Path, content: &str) -> Result<()> {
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
    let mut path = kb_root.to_path_buf();
    let mut parts = Path::new(rel).components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            bail!("invalid staging destination: {rel}");
        };
        path.push(name);
        match fs::symlink_metadata(&path) {
            Ok(m) if parts.peek().is_some() && m.is_dir() => {}
            Ok(m) if parts.peek().is_none() && m.is_file() => {}
            Ok(_) => bail!("unexpected staging destination type: {}", path.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", path.display())),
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
    if !line.contains('\\') {
        return line.to_string();
    }
    line.replace("\\\"", "\"")
        .replace("\\n", "\n")
        .replace("\\t", "\t")
        .replace("\\\\", "\\")
}

fn collect_line(slice: &[u8], r: &mut Redactor) {
    let line = String::from_utf8_lossy(slice);
    if line_may_contain_secret_context(&line) {
        r.collect(&line);
        if line.contains('\\') {
            r.collect(&unescape_json_escapes(&line));
        }
    }
}

/// Lossy, bounded-line secret scanner: rejects non-regular files (FIFO/device/symlink), enforces
/// size cap, and uses `read_until(b'\n')` + `from_utf8_lossy` so a single invalid UTF-8 byte NEVER
/// aborts secret collection for the rest of the file!
fn scan_file_for_secrets(
    path: &Path,
    r: &mut Redactor,
    snapshot: bool,
    plan: Option<&scan::Plan>,
) -> Result<Option<scan::Log>> {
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
        // Single-line JSON exports may legitimately exceed the JSONL line cap.
        (MAX_SECRET_SCAN_BYTES, MAX_SECRET_SCAN_BYTES as usize)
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
        return scan::read(file, meta.len(), r, plan).map(Some);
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
    decoded: HashMap<String, ParseOutcome>,
    redactor: Redactor,
    snapshots: HashMap<String, JsonlCursor>,
    cache_entries: Vec<(String, String, bool)>,
    failed_paths: HashSet<String>,
    incomplete_context: bool,
    warnings: Vec<String>,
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
    plans: &mut scan::Plans,
) -> SecretScanOutput {
    let dirty: HashSet<&Path> = dirty_files.iter().map(|(_, p, _)| p.as_path()).collect();
    let mut global = Redactor::new();
    let mut to_scan: Vec<&(String, PathBuf, String)> = Vec::new();
    for item in all_files {
        let p_str = item.1.to_string_lossy().to_string();
        if !force_rescan
            && !(dirty.contains(item.1.as_path())
                && ((item.0 == "codex" && adapters::compressed_rollout(&item.1))
                    || adapters::export_archive(&item.1, &item.0)))
        {
            if let Some((cached_sig, has_secrets)) = secret_cache.get(&p_str) {
                if cached_sig == &item.2 && !*has_secrets {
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
            let mut snapshot = None;
            let mut decoded = None;
            if path.is_dir() {
                for entry_res in WalkDir::new(path).max_depth(6) {
                    match entry_res {
                        Ok(e) if e.file_type().is_file() => {
                            if let Err(err) = scan_file_for_secrets(e.path(), &mut r, false, None) {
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
                    match adapters::parse_rollout(path, None, None, |line| {
                        collect_line(line, &mut r);
                        // Escaped keys/values can also occur in ignored tool output.
                        if line.contains(&b'\\') && line.windows(2).any(|w| w == br"\u") {
                            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) {
                                collect_line(value.to_string().as_bytes(), &mut r);
                            }
                        }
                    }) {
                        Ok(parsed) => {
                            // Merge decoded context even when only the secret cache
                            // needs refreshing. Retain a snapshot only for dirty rows.
                            collect_decoded(&mut r, &parsed.outcome);
                            if dirty.contains(path.as_path()) {
                                decoded = Some(parsed.outcome);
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
                            if dirty.contains(path.as_path()) {
                                decoded = Some(outcome);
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
                    ) {
                        Ok(s) => snapshot = s,
                        Err(err) => {
                            errs.push(format!("secret-scan failed ({}): {err}", path.display()))
                        }
                    }
                }
            }
            (p_str, dep_sig.clone(), r, errs, snapshot, decoded)
        })
        .collect();

    let mut reused = 0;
    let mut decoded = HashMap::new();
    let mut snapshots = HashMap::new();
    let mut new_cache_entries = Vec::new();
    let mut failed_paths = HashSet::new();
    let mut warnings = Vec::new();
    let mut incomplete_context = false;
    for p in unavailable_secret_paths {
        incomplete_context = true;
        warnings.push(format!(
            "secret-scan context incomplete: previously secret-bearing source unavailable (preserving existing archive): {p}"
        ));
    }
    for (p_str, dep_sig, r, errs, snapshot, outcome) in partials {
        if errs.is_empty() {
            if let Some(outcome) = outcome {
                decoded.insert(p_str.clone(), outcome);
            }
            if let Some(log) = snapshot {
                reused += log.reused;
                plans.update(&p_str, log.plan);
                snapshots.insert(p_str.clone(), log.cursor);
            }
            let has_secrets = r.has_secrets();
            global.merge_from(&r);
            new_cache_entries.push((p_str, dep_sig, has_secrets));
        } else {
            if secret_cache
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
        decoded,
        snapshots,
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
    let _lock = KbReadLock::acquire(kb_root)?;
    let start = Instant::now();
    let discovery = cfg.discover_sources();
    timings.discovery = start.elapsed().as_micros();
    check_discovered(cfg, kb_root, &discovery.sources, timings)
}

/// The caller holds a read lock and may already have discovered the sources for status reporting.
pub fn has_changes_in_sources(
    cfg: &Config,
    kb_root: &Path,
    sources: &[DiscoveredSource],
) -> Result<bool> {
    check_discovered(cfg, kb_root, sources, &mut SourceTimings::default())
}

fn check_discovered(
    cfg: &Config,
    kb_root: &Path,
    sources: &[DiscoveredSource],
    timings: &mut SourceTimings,
) -> Result<bool> {
    let start = Instant::now();
    match Database::schema_state(kb_root) {
        SchemaState::Fresh => return Ok(sources.iter().any(|s| !s.files.is_empty())),
        SchemaState::Outdated(_) | SchemaState::Corrupt(_) => return Ok(true),
        SchemaState::Current => {}
    }
    let db = Database::open_readonly(kb_root)?;
    if kb_root.join("_system/build.intent").exists()
        || db.get_meta("build_in_progress")?.as_deref() == Some("1")
        || db.get_meta("pipeline_fingerprint")?.as_deref() != Some(&cfg.pipeline_fingerprint())
        || db.get_meta("tokenizer_fingerprint")?.as_deref() != Some(&cfg.tokenizer_fingerprint())
        || db.get_meta("redact_rules_version")?.as_deref() != Some(REDACT_RULES_VERSION)
    {
        return Ok(true);
    }

    let file_cache = db.file_signatures()?;
    timings.cache_read = start.elapsed().as_micros();
    let start = Instant::now();
    let mut current_paths = HashSet::with_capacity(file_cache.len());
    for src in sources {
        let mut batch = adapters::SignatureBatch::default();
        let pver = adapters::parser_version(&src.agent);
        for f in &src.files {
            let key = f.to_string_lossy();
            if !current_paths.insert(key.clone()) {
                continue;
            }
            if !matches!(file_cache.get(key.as_ref()), Some((agent, signature, version))
                if agent == &src.agent && *version == pver && *signature == batch.signature(f, &src.agent))
            {
                timings.signatures = start.elapsed().as_micros();
                return Ok(true);
            }
        }
    }
    timings.signatures = start.elapsed().as_micros();

    let active_roots = cfg.active_roots();
    for cached_path in file_cache.keys() {
        if !current_paths.contains(cached_path.as_str())
            && is_confirmed_removed(cached_path, &active_roots)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn run_build(cfg: &Config, kb_root: &Path, opts: &BuildOptions) -> Result<BuildSummary> {
    fs::create_dir_all(kb_root.join("raw"))?;
    fs::create_dir_all(kb_root.join("wiki"))?;
    fs::create_dir_all(kb_root.join("_system"))?;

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
    cleanup_stale_tmp_files(&kb_root.join("_system"));
    cleanup_stale_tmp_files(&kb_root.join("wiki"));

    let intent_path = kb_root.join("_system").join("build.intent");
    let prev_intent_leftover = intent_path.exists();

    let (prev_manifest, manifest_corrupt) = load_manifest(kb_root);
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

    let mut db = if use_staging {
        Database::open_at_path(&staging_db_path)?
    } else {
        Database::open(kb_root)?
    };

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

    let discovery = cfg.discover_sources();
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

    let file_cache = if use_staging {
        HashMap::new()
    } else {
        db.load_file_cache()?
    };

    // Build current discovered file inventory with high-precision companion dependency signatures
    let mut all_files: Vec<(String, PathBuf, String)> = Vec::new();
    let mut current_path_set: HashSet<String> = HashSet::new();
    for src in &sources {
        let mut batch = adapters::SignatureBatch::default();
        for f in &src.files {
            let p_str = f.to_string_lossy().to_string();
            if current_path_set.insert(p_str) {
                let dep_sig = batch.signature(f, &src.agent);
                all_files.push((src.agent.clone(), f.clone(), dep_sig));
            }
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
        if !current_path_set.contains(cached_path) {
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
                    replacements.push((cached_path, new.as_str()));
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

    let mut dirty_files: Vec<(String, PathBuf, String)> = Vec::new();
    let mut files_skipped_cached = 0usize;
    for item in &all_files {
        let key = item.1.to_string_lossy().to_string();
        if !use_staging {
            if let Some(cached) = file_cache.get(&key) {
                if cached.dep_sig == item.2
                    && cached.agent == item.0
                    && cached.parser_ver == adapters::parser_version(&item.0)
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
    let missing_managed_raw = !use_staging
        && prev_manifest
            .raw_files
            .iter()
            .any(|r| is_safe_manifest_rel_path(r) && !kb_root.join(r).exists());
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
            crate::recall::refresh_inbox_spans(&db, std::iter::empty())?;
            let topics = db.load_topics(true)?;
            let t_cnt = topics.iter().filter(|t| !t.is_archive).count();
            let a_cnt = topics.iter().filter(|t| t.is_archive).count();
            let g_edges: usize = db
                .conn
                .query_row("SELECT COUNT(*) FROM entity_edges", [], |r| r.get(0))
                .unwrap_or(0);
            let sessions_total = db.count_sessions()?;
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
        let all_sessions = db.load_all_sessions()?;
        crate::recall::refresh_inbox_spans(&db, std::iter::empty())?;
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
    let secret_cache = if use_staging || redact_rules_changed {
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
    let mut scan_out = collect_global_redactor_incremental(
        &all_files,
        &dirty_files,
        &secret_cache,
        &unavailable_secret_paths,
        use_staging || redact_rules_changed,
        &mut plans,
    );
    finish_stage("scan");
    let mut redactor = scan_out.redactor;
    let mut new_secret_cache_entries = scan_out.cache_entries;
    let scan_failed_paths = scan_out.failed_paths;
    warnings.extend(scan_out.warnings);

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
            let topics = db.load_topics(true).unwrap_or_default();
            let t_cnt = topics.iter().filter(|t| !t.is_archive).count();
            let a_cnt = topics.iter().filter(|t| t.is_archive).count();
            let g_edges: usize = db
                .conn
                .query_row("SELECT COUNT(*) FROM entity_edges", [], |r| r.get(0))
                .unwrap_or(0);
            let gate = existing_gate.unwrap_or_else(|| {
                compute_gate(cfg, &db.load_all_sessions().unwrap_or_default(), &topics)
            });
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
                files_failed: dirty_files.len(),
                sessions_total: existing_sessions_count,
                sessions_upserted: 0,
                sessions_deleted: 0,
                topic_pages: t_cnt,
                archive_pages: a_cnt,
                graph_edges: g_edges,
                secrets_masked: redactor.secret_count(),
                warnings,
                gate,
            });
        }
    }

    // Step B: Parse dirty files whose secret scan succeeded (fail-closed on scan failures!).
    let mut files_failed = 0usize;
    let parse_candidates: Vec<(String, PathBuf, String)> = dirty_files
        .into_iter()
        .filter(|(_, p, _)| {
            let ps = p.to_string_lossy().to_string();
            if scan_failed_paths.contains(&ps) {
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
            && cached.is_some_and(|m| {
                m.agent == agent
                    && m.parser_ver == adapters::parser_version(&agent)
                    && m.session_ids.len() == 1
            }) {
            db.jsonl_checkpoint(&key, &agent)?
        } else {
            None
        };
        let scanned = scan_out.decoded.remove(key.as_ref());
        resumable.push((agent, path, dep_sig, log, checkpoint, scanned));
    }
    let parsed_results: Vec<_> = resumable
        .into_par_iter()
        .map(|(agent, path, dep_sig, log, checkpoint, scanned)| {
            let already_collected = scanned.is_some();
            let was_excluding = adapters::is_codex_history(&path)
                && inventory_cache
                    .get(path.to_string_lossy().as_ref())
                    .is_some_and(|prev| !prev.excluded_ids.is_empty());
            let res = if was_excluding && !adapters::codex_state_available(&path) {
                Err(anyhow::anyhow!(
                    "Codex state unavailable; preserving prior exclusions and history"
                ))
            } else if let Some(outcome) = scanned {
                Ok(ParsedSource::from(outcome))
            } else if log {
                let snapshot = scan_out.snapshots.get(path.to_string_lossy().as_ref());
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

    finish_stage("parse");
    // Also collect from decoded parsed fields (catches any escaped format missed by raw line scan).
    let mut secret_cache_has_secrets_idx: HashMap<String, usize> = HashMap::new();
    for (idx, (p, _, _)) in new_secret_cache_entries.iter().enumerate() {
        secret_cache_has_secrets_idx.insert(p.clone(), idx);
    }
    for (path_str, _, dep_sig, already_collected, res) in &parsed_results {
        if *already_collected {
            continue;
        }
        if let Ok(parsed) = res {
            let before = redactor.secret_count();
            collect_decoded(&mut redactor, &parsed.outcome);
            if redactor.secret_count() > before {
                if let Some(&idx) = secret_cache_has_secrets_idx.get(path_str) {
                    new_secret_cache_entries[idx].2 = true;
                } else {
                    new_secret_cache_entries.push((path_str.clone(), dep_sig.clone(), true));
                }
            }
        }
    }
    redactor.finalize();
    let secrets_masked = redactor.secret_count();
    let redact_fp = redactor.context_fingerprint_with_salt(&redact_salt);
    let redact_changed = !use_staging
        && ((prev_redact_fp.is_empty() && existing_sessions_count > 0)
            || (!prev_redact_fp.is_empty() && prev_redact_fp != redact_fp));

    finish_stage("collect");
    let mut files_parsed = 0usize;
    let mut files_appended = 0;
    let mut jsonl_bytes_reused = 0;
    let mut dirty_db_updates: Vec<DirtyFileUpdate> = Vec::new();
    let mut affected_canonicals: HashSet<String> = HashSet::new();

    for (path_str, agent, dep_sig, _, res) in parsed_results {
        let pver = adapters::parser_version(&agent);
        let ParsedSource {
            outcome,
            cursor,
            reused,
        } = match res {
            Ok(parsed) => parsed,
            Err(err) => {
                files_failed += 1;
                warnings.push(format!("parse failed ({path_str}): {err}"));
                continue;
            }
        };
        let (batch, excluded_ids) = match outcome {
            ParseOutcome::Empty => {
                if !use_staging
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
                (Vec::new(), Vec::new())
            }
            ParseOutcome::Excluded(ids) => (Vec::new(), ids),
            ParseOutcome::Sessions(batch) => (batch, Vec::new()),
            ParseOutcome::Mixed(batch, ids) => (batch, ids),
        };
        files_parsed += 1;
        if reused > 0 {
            files_appended += 1;
            jsonl_bytes_reused += reused;
        }
        affected_canonicals.extend(excluded_ids.iter().cloned());
        // A resumable Claude prefix must be lossless. Never replay a
        // sanitized title or turn as if it were the original parser state.
        let rows: Vec<_> = batch
            .par_iter()
            .map(|raw| sanitize_record(raw, &path_str, &redactor))
            .collect();
        let cursor = cursor.filter(|_| agent != "claude" || matches!((batch.as_slice(),rows.as_slice()),([raw],[row]) if raw.title==row.title && raw.cwd==row.cwd && raw.prompts==row.prompts && raw.asst==row.asst));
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
        let mut ex = HashSet::new();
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

        for cid in &sorted {
            if excluded_canonicals.contains(cid) {
                deletes.push(cid.clone());
                continue;
            }
            let previous = db_ref.load_source_records_for_canonical(cid)?;
            let mut candidates: Vec<_> = previous
                .iter()
                .filter(|r| {
                    !removed_set.contains(r.source_path.as_str())
                        && !dirty_path_set.contains(r.source_path.as_str())
                })
                .collect();
            if let Some(new_rows) = dirty_by_cid.get(cid.as_str()) {
                candidates.extend(new_rows.iter().copied());
            }
            candidates.sort_by(|a, b| {
                b.msgs
                    .cmp(&a.msgs)
                    .then_with(|| b.raw_chars.cmp(&a.raw_chars))
                    .then_with(|| b.source_priority.cmp(&a.source_priority))
                    .then_with(|| a.source_path.cmp(&b.source_path))
            });
            if candidates.is_empty() {
                deletes.push(cid.clone());
                continue;
            }
            // Compare the complete ordered input, not just the selected body:
            // other copies can supply titles, workspaces and timestamps. An
            // unexcluded session may still need to be restored to the index.
            if !reindex_all
                && previous.iter().eq(candidates.iter().copied())
                && present.exists([cid])?
            {
                continue;
            }
            if let Some(clean) = merge_and_extract_winner(&candidates, red) {
                let rel_raw = raw_snapshot_rel_path(&clean.canonical_id, clean.end);
                if !reindex_all
                    && indexed.exists([cid, &clean.source_path, &rel_raw, &clean.content_hash])?
                {
                    continue;
                }
                upserts.push((clean, rel_raw, Vec::new()));
            } else {
                deletes.push(cid.clone());
            }
        }
        Ok((upserts, deletes))
    };

    let mut active_excluded =
        collect_active_exclusions(&file_cache, &removed_paths, &dirty_db_updates);
    active_excluded.extend(hidden.ids.iter().cloned());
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
    if !new_secret_cache_entries.is_empty() {
        db.upsert_file_secret_cache(&new_secret_cache_entries)?;
    }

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
    for (clean, rel_raw, _) in &to_upsert {
        let raw_md = render_raw_snapshot(clean, &redactor);
        if use_staging {
            atomic_write(&out_root.join(rel_raw), &raw_md)?;
        } else {
            atomic_write_if_changed(&out_root.join(rel_raw), &raw_md)?;
        }
    }

    let sessions_upserted = to_upsert.len();
    // SINGLE ATOMIC IMMEDIATE TRANSACTION for file_cache + source_records + deletions + sessions + FTS5!
    let (deleted_raw_paths, applied) = db.commit_incremental_atomically(
        &removed_paths,
        &dirty_db_updates,
        &to_delete,
        &to_upsert,
        &tokenizer,
    )?;
    source_record_changes += applied;
    crate::recall::refresh_inbox_spans(
        &db,
        to_upsert.iter().map(|(s, _, _)| s.canonical_id.as_str()),
    )?;
    db.update_health()?;
    let sessions_deleted = if use_staging {
        staging_deleted_count
    } else {
        deleted_raw_paths.len()
    };

    finish_stage("index");
    let all_sessions = db.load_all_sessions()?;
    let sessions_total = all_sessions.len();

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
        )?;

    finish_stage("views");
    // Compute retained raw files & pending cleanup
    let active_raw_set: HashSet<String> =
        all_sessions.iter().map(|s| s.raw_md_path.clone()).collect();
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
        let staged_files = managed.map(String::as_str).chain([
            "_system/engram.db",
            "index.md",
            "_system/graph.json",
            "_system/gate.json",
            "_system/manifest.json",
        ]);
        for rel in staged_files.clone() {
            if !fs::symlink_metadata(staging_dir.join(rel))?.is_file() {
                bail!("expected a regular staged file: {rel}");
            }
            check_promotion_target(kb_root, rel)?;
        }
        for rel in [
            "_system/build.intent",
            "_system/last_build.json",
            "_system/engram.db-wal",
            "_system/engram.db-shm",
            "_system/engram.db-journal",
        ] {
            check_promotion_target(kb_root, rel)?;
        }

        if private_publish {
            check_promotion_target(kb_root, crate::privacy::FILE)?;
            for target in crate::privacy::ARCHIVE_BACKUPS {
                check_promotion_target(kb_root, target)?;
            }
            crate::bindings::Bindings::load(&Database::open_readonly(kb_root)?)?;
            crate::memory::validate_store(kb_root)?;
        } else if live_db_path.exists() {
            let backup = "_system/engram.db.bak";
            check_promotion_target(kb_root, backup)?;
            let staged_backup = staging_dir.join(backup);
            // Include committed WAL pages. Keep the source read-only without query_only,
            // which would also block SQLite from writing the new snapshot.
            rusqlite::Connection::open_with_flags(
                &live_db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?
            .execute(
                "VACUUM INTO ?1",
                [staged_backup.to_str().context("invalid backup path")?],
            )
            .context("failed to back up live archive")?;
            let scrubbed = Database::scrub_legacy_secret_cache_at_path(&staged_backup)
                .context("failed to scrub legacy secret cache from backup")?;
            if live_had_legacy_secret_cache && !scrubbed {
                bail!("legacy secret cache was not scrubbed from backup");
            }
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
        for rel in staged_files {
            let dst = kb_root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::rename(staging_dir.join(rel), &dst)
                .with_context(|| format!("failed to publish {}", dst.display()))?;
        }

        // Prune obsolete managed wiki pages & stale raw snapshots from live KB (preserving unmanaged wiki files!)
        let new_wiki_set: HashSet<String> = new_wiki_files.iter().cloned().collect();
        let mut managed_prev_wiki: HashSet<String> =
            prev_manifest.wiki_files.iter().cloned().collect();
        if manifest_corrupt {
            collect_generated_wiki_files(&kb_root.join("wiki"), &mut managed_prev_wiki);
        }
        for old_w in managed_prev_wiki {
            if !new_wiki_set.contains(&old_w) && is_safe_manifest_rel_path(&old_w) {
                if let Err(e) = fs::remove_file(kb_root.join(&old_w)) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        warnings.push(format!("failed removing stale wiki {old_w}: {e}"));
                        pending_cleanup.push(old_w);
                    }
                }
            }
        }
        for old_raw in prune_candidates {
            if !is_safe_manifest_rel_path(&old_raw) {
                warnings.push(format!("ignored unsafe manifest path: {old_raw}"));
                continue;
            }
            if !active_raw_set.contains(&old_raw) && !new_wiki_set.contains(&old_raw) {
                if let Err(e) = fs::remove_file(kb_root.join(&old_raw)) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        warnings.push(format!("failed removing stale file {old_raw}: {e}"));
                        pending_cleanup.push(old_raw);
                    }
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
                if let Err(e) = fs::remove_file(kb_root.join(&old_raw)) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        warnings.push(format!("failed removing stale file {old_raw}: {e}"));
                        pending_cleanup.push(old_raw);
                    }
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

    let joined_all = format!("{}\n{}", prompts.join("\n"), asst.join("\n"));
    let raw_chars = joined_all.chars().count();
    let tokens = est_tokens(&joined_all);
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
) -> Result<(usize, usize, usize, GateState, Vec<String>)> {
    let n_sessions = sessions.len();

    let mut df_low: HashMap<String, usize> = HashMap::new();
    let mut title_df_low: HashMap<String, usize> = HashMap::new();
    let mut display_votes: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut per_session_terms: HashMap<String, HashMap<String, f64>> = HashMap::new();

    let tok_fp = cfg.tokenizer_fingerprint();
    let cached_terms = db.load_session_cluster_terms()?;
    let mut new_term_upserts: Vec<(String, CachedClusterTerms)> = Vec::new();
    let active_cids: HashSet<&str> = sessions.iter().map(|s| s.canonical_id.as_str()).collect();
    let stale_term_cids: Vec<String> = cached_terms
        .keys()
        .filter(|cid| !active_cids.contains(cid.as_str()))
        .cloned()
        .collect();

    for s in sessions {
        let (title_terms, prompt_terms) = match cached_terms.get(&s.canonical_id) {
            Some(c) if c.content_hash == s.content_hash && c.tok_fp == tok_fp => {
                (c.title_terms.clone(), c.prompt_terms.clone())
            }
            _ => {
                let tt = tokenizer.extract_topic_terms(&s.title);
                let pt = tokenizer.extract_topic_terms(&s.prompts.join("\n"));
                new_term_upserts.push((
                    s.canonical_id.clone(),
                    CachedClusterTerms {
                        content_hash: s.content_hash.clone(),
                        tok_fp: tok_fp.clone(),
                        title_terms: tt.clone(),
                        prompt_terms: pt.clone(),
                    },
                ));
                (tt, pt)
            }
        };

        let mut combined_low: HashMap<String, f64> = HashMap::new();
        let mut seen_title_low: HashSet<String> = HashSet::new();

        for (t, c) in &title_terms {
            let low = t.to_lowercase();
            *display_votes
                .entry(low.clone())
                .or_default()
                .entry(t.clone())
                .or_insert(0) += *c * 3;
            *combined_low.entry(low.clone()).or_insert(0.0) += (*c as f64) * 3.0;
            if seen_title_low.insert(low.clone()) {
                *title_df_low.entry(low).or_insert(0) += 1;
            }
        }
        for (t, c) in &prompt_terms {
            let low = t.to_lowercase();
            *display_votes
                .entry(low.clone())
                .or_default()
                .entry(t.clone())
                .or_insert(0) += *c;
            *combined_low.entry(low.clone()).or_insert(0.0) += *c as f64;
        }
        for low in combined_low.keys() {
            *df_low.entry(low.clone()).or_insert(0) += 1;
        }
        per_session_terms.insert(s.canonical_id.clone(), combined_low);
    }
    db.sync_session_cluster_terms(&new_term_upserts, &stale_term_cids)?;

    let display_name: HashMap<String, String> = display_votes
        .into_iter()
        .map(|(low, votes)| {
            let best = votes
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(name, _)| name)
                .unwrap_or_else(|| low.clone());
            (low, best)
        })
        .collect();

    let max_df = ((n_sessions as f64) * cfg.clustering.max_topic_df_ratio)
        .ceil()
        .max(14.0) as usize;
    let min_df = cfg.clustering.min_sessions_per_topic.max(2);

    let mut topic_candidates: Vec<(String, String, f64)> = Vec::new();
    for (low, &d) in &df_low {
        if d < min_df || (n_sessions >= 20 && d > max_df) {
            continue;
        }
        let td = *title_df_low.get(low).unwrap_or(&0);
        let disp = display_name
            .get(low)
            .cloned()
            .unwrap_or_else(|| low.clone());
        if !disp.is_ascii() && disp.chars().count() == 2 && td == 0 && d < 3 {
            continue;
        }
        let idf = (((n_sessions + 1) as f64) / ((d as f64) + 0.5))
            .ln()
            .max(0.1);
        let len_bonus = ((disp.chars().count() as f64) + 1.0).ln();
        let score = ((td as f64) * 4.0 + (d as f64)) * idf * len_bonus;
        topic_candidates.push((low.clone(), disp, score));
    }
    topic_candidates.sort_by(|a, b| {
        b.2.partial_cmp(&a.2)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    topic_candidates.truncate(cfg.clustering.max_topics);

    let topic_rank: HashMap<String, (String, f64)> = topic_candidates
        .iter()
        .map(|(low, disp, sc)| (low.clone(), (disp.clone(), *sc)))
        .collect();

    let mut session_to_entities: HashMap<String, Vec<String>> = HashMap::new();
    let mut session_candidates: HashMap<String, Vec<(String, f64)>> = HashMap::new();

    for s in sessions {
        let mut matched: Vec<(String, f64)> = Vec::new();
        let mut entities: Vec<(String, f64)> = Vec::new();
        if let Some(tmap) = per_session_terms.get(&s.canonical_id) {
            for (low, &w) in tmap {
                let d = *df_low.get(low).unwrap_or(&1) as f64;
                let idf = (((n_sessions + 1) as f64) / (d + 0.5)).ln().max(0.1);
                let disp = display_name
                    .get(low)
                    .cloned()
                    .unwrap_or_else(|| low.clone());
                entities.push((disp, w * idf));
                if let Some((canon_disp, tscore)) = topic_rank.get(low) {
                    matched.push((canon_disp.clone(), w * (1.0 + tscore.ln().max(0.0))));
                }
            }
        }
        entities.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        session_to_entities.insert(
            s.canonical_id.clone(),
            entities.into_iter().take(8).map(|(e, _)| e).collect(),
        );

        matched.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        session_candidates.insert(s.canonical_id.clone(), matched);
    }

    let mut pass1_counts: HashMap<String, usize> = HashMap::new();
    for cands in session_candidates.values() {
        for (topic, _) in cands.iter().take(cfg.clustering.max_topics_per_session) {
            *pass1_counts.entry(topic.clone()).or_insert(0) += 1;
        }
    }
    let valid_topics: Vec<String> = topic_candidates
        .iter()
        .map(|(_, disp, _)| disp.clone())
        .filter(|t| *pass1_counts.get(t).unwrap_or(&0) >= min_df)
        .collect();
    let valid_set: HashSet<&String> = valid_topics.iter().collect();

    let mut topic_to_sessions: HashMap<String, Vec<String>> = HashMap::new();
    let mut session_to_topics: HashMap<String, Vec<String>> = HashMap::new();
    let mut leftovers: Vec<String> = Vec::new();

    for s in sessions {
        let assigned: Vec<String> = session_candidates
            .get(&s.canonical_id)
            .map(|cands| {
                cands
                    .iter()
                    .filter(|(t, _)| valid_set.contains(t))
                    .take(cfg.clustering.max_topics_per_session)
                    .map(|(t, _)| t.clone())
                    .collect()
            })
            .unwrap_or_default();
        if assigned.is_empty() {
            leftovers.push(s.canonical_id.clone());
        } else {
            for t in &assigned {
                topic_to_sessions
                    .entry(t.clone())
                    .or_default()
                    .push(s.canonical_id.clone());
            }
            session_to_topics.insert(s.canonical_id.clone(), assigned);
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
    let final_set: HashSet<&String> = final_topics.iter().collect();

    // Entity / Topic Co-occurrence Graph keyed by `canonical_id` (no cross-agent bare ID collision!)
    let mut node_counts: HashMap<String, usize> = HashMap::new();
    let mut edge_acc: HashMap<(String, String), Vec<String>> = HashMap::new();
    for s in sessions {
        let mut nodes_low: Vec<String> = Vec::new();
        let mut seen_n: HashSet<String> = HashSet::new();
        if let Some(ts) = session_to_topics.get(&s.canonical_id) {
            for t in ts {
                let low = t.to_lowercase();
                if seen_n.insert(low.clone()) {
                    nodes_low.push(low);
                }
            }
        }
        if let Some(ents) = session_to_entities.get(&s.canonical_id) {
            for e in ents.iter().take(5) {
                let low = e.to_lowercase();
                if seen_n.insert(low.clone()) {
                    nodes_low.push(low);
                }
            }
        }
        nodes_low.truncate(6);
        for low in &nodes_low {
            let disp = display_name
                .get(low)
                .cloned()
                .unwrap_or_else(|| low.clone());
            *node_counts.entry(disp).or_insert(0) += 1;
        }
        for i in 0..nodes_low.len() {
            for j in (i + 1)..nodes_low.len() {
                let da = display_name
                    .get(&nodes_low[i])
                    .cloned()
                    .unwrap_or_else(|| nodes_low[i].clone());
                let db_n = display_name
                    .get(&nodes_low[j])
                    .cloned()
                    .unwrap_or_else(|| nodes_low[j].clone());
                let (a, b) = if da <= db_n { (da, db_n) } else { (db_n, da) };
                edge_acc
                    .entry((a, b))
                    .or_default()
                    .push(s.canonical_id.clone());
            }
        }
    }

    let mut graph_edges: Vec<GraphEdge> = edge_acc
        .into_iter()
        .filter(|(_, sids)| sids.len() >= 2)
        .map(|((source, target), mut sids)| {
            sids.sort();
            sids.dedup();
            let weight = sids.len();
            GraphEdge {
                source,
                target,
                weight,
                sessions: sids,
            }
        })
        .collect();
    graph_edges.sort_by(|a, b| {
        b.weight
            .cmp(&a.weight)
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.target.cmp(&b.target))
    });
    graph_edges.truncate(500);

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

    let mut session_wiki_links: HashMap<String, Vec<String>> = HashMap::new();
    let mut new_wiki_files: Vec<String> = Vec::new();

    for topic in &final_topics {
        let Some(cids) = topic_to_sessions.get(topic) else {
            continue;
        };
        let slug = unique_slug(topic, &mut used_slugs);
        let rel_path = format!("wiki/{slug}.md");
        let related: Vec<String> = related_topics_map
            .get(topic)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(5)
            .collect();
        let (md, meta) = render_topic_page(
            cfg,
            topic,
            &slug,
            &rel_path,
            cids,
            &related,
            &sess_by_cid,
            &session_to_entities,
            false,
            redactor,
        );
        if incremental_diff {
            atomic_write_if_normalized_changed(
                &out_root.join(&rel_path),
                &md,
                normalize_wiki_for_diff,
            )?;
        } else {
            atomic_write(&out_root.join(&rel_path), &md)?;
        }
        new_wiki_files.push(rel_path);
        for cid in cids {
            session_wiki_links
                .entry(cid.clone())
                .or_default()
                .push(slug.clone());
        }
        all_pages.push(meta);
    }
    let topic_pages_count = all_pages.len();

    let mut by_month: HashMap<String, Vec<String>> = HashMap::new();
    for cid in &leftovers {
        if let Some(s) = sess_by_cid.get(cid.as_str()) {
            by_month
                .entry(format_ym(s.end))
                .or_default()
                .push(cid.clone());
        }
    }
    let mut months: Vec<String> = by_month.keys().cloned().collect();
    months.sort_by(|a, b| b.cmp(a));
    for ym in months {
        let cids = &by_month[&ym];
        let title = format!("{ym} 会话档案");
        let slug = unique_slug(&format!("archive-{ym}"), &mut used_slugs);
        let rel_path = format!("wiki/{slug}.md");
        let (md, meta) = render_topic_page(
            cfg,
            &title,
            &slug,
            &rel_path,
            cids,
            &[],
            &sess_by_cid,
            &session_to_entities,
            true,
            redactor,
        );
        if incremental_diff {
            atomic_write_if_normalized_changed(
                &out_root.join(&rel_path),
                &md,
                normalize_wiki_for_diff,
            )?;
        } else {
            atomic_write(&out_root.join(&rel_path), &md)?;
        }
        new_wiki_files.push(rel_path);
        for cid in cids {
            session_wiki_links
                .entry(cid.clone())
                .or_default()
                .push(slug.clone());
        }
        all_pages.push(meta);
    }
    let archive_pages_count = all_pages.len() - topic_pages_count;

    // In incremental mode, remove stale managed wiki files directly; staging mode prunes during promotion.
    if incremental_diff {
        let new_wiki_set: HashSet<String> = new_wiki_files.iter().cloned().collect();
        for old_w in &managed_prev_set {
            if !new_wiki_set.contains(old_w) && is_safe_manifest_rel_path(old_w) {
                if let Err(e) = fs::remove_file(out_root.join(old_w)) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        new_wiki_files.push(old_w.clone());
                    }
                }
            }
        }
    }

    let tag_updates: Vec<SessionTagUpdate> = sessions
        .iter()
        .filter_map(|s| {
            let tags = session_to_topics
                .get(&s.canonical_id)
                .cloned()
                .unwrap_or_default();
            let ents = session_to_entities
                .get(&s.canonical_id)
                .cloned()
                .unwrap_or_default();
            let pages = session_wiki_links
                .get(&s.canonical_id)
                .cloned()
                .unwrap_or_default();
            let tags_changed = tags != s.tags || ents != s.entities;
            if tags_changed || pages != s.wiki_pages {
                Some((s.doc_id, tags, ents, pages, tags_changed))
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
        edges: graph_edges.clone(),
    };
    let graph_json = serde_json::to_string_pretty(&graph)?;
    if incremental_diff {
        atomic_write_if_normalized_changed(
            &out_root.join("_system").join("graph.json"),
            &graph_json,
            normalize_graph_for_diff,
        )?;
    } else {
        atomic_write(&out_root.join("_system").join("graph.json"), &graph_json)?;
    }

    let index_md = render_index(&all_pages, &graph_edges, sessions.len());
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
        graph_edges.len(),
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
    let mut seen_art: HashSet<String> = HashSet::new();
    for s in &members {
        for a in &s.artifacts {
            if seen_art.insert(a.value.clone()) {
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
        let mut set: Vec<String> = members.iter().map(|s| s.agent.clone()).collect();
        set.sort();
        set.dedup();
        set.into_iter().map(|a| yaml_quote(&a)).collect()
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

fn render_raw_snapshot(s: &CleanSession, redactor: &Redactor) -> String {
    let mut out = format!(
        "---\nid: {}\ncanonical_id: {}\nagent: {}\ntitle: {}\ncwd: {}\nstart: {}\nend: {}\nmsgs: {}\ntokens: {}\ngenerated_by: {GENERATOR}\n---\n\n# {}\n\n",
        yaml_quote(&s.id),
        yaml_quote(&s.canonical_id),
        yaml_quote(&s.agent),
        yaml_quote(&s.title),
        yaml_quote(&s.cwd),
        yaml_quote(&format_ymdhms(s.start)),
        yaml_quote(&format_ymdhms(s.end)),
        s.msgs,
        s.tokens,
        s.title
    );

    out.push_str("## 用户请求\n\n");
    for (i, p) in s.prompts.iter().enumerate() {
        out.push_str(&format!("{}. {}\n\n", i + 1, clip_str(p, 1000)));
    }

    if !s.conclusions.is_empty() {
        out.push_str("## 抽取结论\n\n");
        for c in &s.conclusions {
            out.push_str(&format!("- [{}] {}\n", c.kind, c.text));
        }
        out.push('\n');
    }

    if !s.artifacts.is_empty() {
        out.push_str("## 产物与命令\n\n");
        for a in &s.artifacts {
            out.push_str(&format!("- `{}` `{}`\n", a.kind, a.value));
        }
        out.push('\n');
    }

    if !s.asst.is_empty() {
        out.push_str("## 末段助手摘录\n\n");
        let start = s.asst.len().saturating_sub(3);
        for a in &s.asst[start..] {
            out.push_str(&format!("{}\n\n---\n\n", clip_str(a, 1500)));
        }
    }

    let prompts_truncated = s.prompts.iter().any(|p| p.chars().count() > 1000);
    let asst_truncated = s.asst.len() > 3 || s.asst.iter().any(|a| a.chars().count() > 1500);
    if prompts_truncated || asst_truncated {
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
        for entry_res in WalkDir::new(&raw_dir) {
            let entry = match entry_res {
                Ok(e) => e,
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
                raw_on_disk.insert(rel.clone());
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
                                file: rel,
                                severity: "leak".to_string(),
                                message: format!("疑似凭据类别: {}", hits.join(", ")),
                            });
                        }
                    }
                }
            }
        }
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
        let db_sessions = db.load_all_sessions()?;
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
        let mut expected_raw: HashSet<String> = HashSet::new();
        for s in &db_sessions {
            expected_raw.insert(s.raw_md_path.clone());
            if !kb_root.join(&s.raw_md_path).exists() {
                structural_errors += 1;
                issues.push(LintIssue {
                    file: s.raw_md_path.clone(),
                    severity: "error".to_string(),
                    message: format!("DB 会话 {} 引用的 raw 文件缺失", s.canonical_id),
                });
            }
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
    fn codex_log_reads_the_scanned_prefix_despite_live_appends_but_rejects_rewrites() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("rollout-live.jsonl");
        let original=concat!(
            "{\"type\":\"session_meta\",\"timestamp\":1765000000,\"payload\":{\"session_id\":\"live\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"before\"}}\n"
        );
        let appended="{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"later\"}}\n";
        fs::write(&path, original).unwrap();
        let snapshot = scan_file_for_secrets(&path, &mut Redactor::new(), true, None)
            .unwrap()
            .unwrap()
            .cursor;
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
