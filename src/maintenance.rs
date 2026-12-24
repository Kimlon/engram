//! Offline backup, restore and upgrade rehearsal. SQLite is only opened on copies.
use crate::builder::{run_build, run_lint, BuildOptions};
use crate::config::Config;
use crate::db::{Database, SCHEMA_VERSION};
use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::Path;
use tempfile::{Builder, TempDir};
use walkdir::WalkDir;

const DB: &str = "_system/engram.db";
const FORMAT: u32 = 1;

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    files: BTreeMap<String, String>,
    bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub schema: String,
    pub sessions: usize,
    pub files: usize,
    pub bytes: u64,
    pub quick_check: &'static str,
}

#[derive(Debug, Serialize)]
pub struct UpgradeCheck {
    pub schema_before: String,
    pub schema_target: &'static str,
    pub migration_required: bool,
    pub sessions_before: usize,
    pub sessions_after: usize,
    pub added: usize,
    pub removed: usize,
    pub removed_excluded: usize,
    pub files_failed: usize,
    pub warnings: usize,
    pub leak_count: usize,
    pub structural_errors: usize,
    pub io_errors: usize,
    pub ready: bool,
}

fn private_dir<'a>() -> Builder<'a, 'a> {
    let mut builder = Builder::new();
    builder.prefix("engram-upgrade-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder
}

fn require_dir(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "expected a real directory, not a symlink"
    );
    Ok(())
}

fn output(source: &Path, dest: &Path) -> Result<TempDir> {
    require_dir(source)?;
    let name = dest
        .file_name()
        .context("a new destination name is required")?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent
        .canonicalize()
        .context("destination parent must exist")?;
    ensure!(
        !parent.starts_with(source.canonicalize()?),
        "destination cannot be nested in the source"
    );
    // Exclusive directory creation even for an existing empty directory. Errors
    // remove only the new directory we own, never the original destination.
    private_dir()
        .prefix(name)
        .rand_bytes(0)
        .tempdir_in(parent)
        .context("destination must be a new directory")
}

fn copy_tree(source: &Path, dest: &Path, live: bool) -> Result<()> {
    require_dir(source)?;
    for entry in WalkDir::new(source).follow_root_links(false).min_depth(1) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(source)?;
        let out = dest.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir(out)?;
        } else {
            ensure!(
                entry.file_type().is_file(),
                "backup refuses symlinks and special files"
            );
            // SQLite reconstructs shared memory from the committed WAL.
            if live && rel == Path::new("_system/engram.db-shm") {
                continue;
            }
            let mut file = File::create_new(out)?;
            io::copy(&mut File::open(entry.path())?, &mut file)?;
        }
    }
    Ok(())
}

fn capture(root: &Path, dest: &Path) -> Result<()> {
    require_dir(root)?;
    let system = root.join("_system");
    require_dir(&system)?;
    let lock_path = system.join("build.lock");
    ensure!(
        fs::symlink_metadata(&lock_path)?.is_file(),
        "invalid archive lock"
    );
    // No creation or unlocked fallback on read errors. All Engram writers
    // hold this lock exclusively, including personal metadata changes.
    let lock = File::open(lock_path)?;
    lock.try_lock_shared()
        .context("archive is busy; retry after the writer finishes")?;
    for marker in ["build.intent", "staging", "engram.db.staging"] {
        ensure!(
            !system.join(marker).try_exists()?,
            "interrupted build; run engram build to repair first"
        );
    }
    copy_tree(root, dest, true)?;
    drop(lock);

    let path = dest.join(DB);
    let db = Database {
        conn: Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?,
        path,
    };
    db.checkpoint_and_close()?;
    Ok(())
}

fn inspect(root: &Path) -> Result<(Database, String)> {
    let db = Database::open_readonly(root)?;
    let result: String = db
        .conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    ensure!(result == "ok", "SQLite quick_check failed");
    let schema = db
        .get_meta("schema_version")?
        .context("missing archive schema")?;
    let version = schema.parse::<u32>().context("unknown archive schema")?;
    ensure!(
        version > 0 && version <= SCHEMA_VERSION.parse::<u32>()?,
        "unsupported archive schema"
    );
    ensure!(
        db.get_meta("build_in_progress")?.as_deref() != Some("1"),
        "interrupted build; run engram build to repair first"
    );
    ensure!(
        !db.has_legacy_plaintext_secret_cache()?,
        "legacy archive contains a plaintext secret cache"
    );
    crate::privacy::Policy::load(root)?.verify(&db)?;
    Ok((db, schema))
}

fn inventory(root: &Path) -> Result<Manifest> {
    let mut files = BTreeMap::new();
    let mut bytes = 0;
    for entry in WalkDir::new(root) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        ensure!(entry.file_type().is_file(), "invalid snapshot entry");
        let rel = entry
            .path()
            .strip_prefix(root)?
            .to_str()
            .context("invalid filename")?;
        let path = rel.replace(std::path::MAIN_SEPARATOR, "/");
        let mut hash = digest_io::IoWrapper(Sha256::new());
        bytes += io::copy(&mut File::open(entry.path())?, &mut hash)?;
        files.insert(path, hex::encode(hash.0.finalize()));
    }
    Ok(Manifest {
        format: FORMAT,
        files,
        bytes,
    })
}

fn summary(root: &Path, manifest: &Manifest) -> Result<Snapshot> {
    let (db, schema) = inspect(root)?;
    Ok(Snapshot {
        schema,
        sessions: db.count_sessions()?,
        files: manifest.files.len(),
        bytes: manifest.bytes,
        quick_check: "ok",
    })
}

pub fn backup(root: &Path, dest: &Path) -> Result<Snapshot> {
    let dir = output(root, dest)?;
    let payload = dir.path().join("archive");
    fs::create_dir(&payload)?;
    capture(root, &payload)?;
    let manifest = inventory(&payload)?;
    let report = summary(&payload, &manifest)?;
    let file = File::create_new(dir.path().join("manifest.json"))?;
    serde_json::to_writer_pretty(&file, &manifest)?;
    file.sync_all()?;
    let _ = dir.keep();
    Ok(report)
}

pub fn restore(source: &Path, dest: &Path) -> Result<Snapshot> {
    let dir = output(source, dest)?;
    let manifest = source.join("manifest.json");
    ensure!(
        fs::symlink_metadata(&manifest)?.is_file(),
        "invalid backup manifest"
    );
    let expected: Manifest = serde_json::from_reader(File::open(manifest)?)?;
    ensure!(expected.format == FORMAT, "unsupported backup format");
    // Never use paths from the manifest to open files. Verify the actual
    // destination bytes, including any unexpected files, before opening SQLite.
    copy_tree(&source.join("archive"), dir.path(), false)?;
    ensure!(
        inventory(dir.path())? == expected,
        "backup checksum or file list mismatch"
    );
    let report = summary(dir.path(), &expected)?;
    let _ = dir.keep();
    Ok(report)
}

pub fn check(cfg: &Config, root: &Path) -> Result<UpgradeCheck> {
    let temp = std::env::temp_dir().canonicalize()?;
    ensure!(
        !temp.starts_with(root.canonicalize()?),
        "temporary directory is inside the archive"
    );
    let rehearsal = private_dir().tempdir_in(temp)?;
    let copy = rehearsal.path();
    capture(root, copy)?;
    let (db, schema_before) = inspect(copy)?;
    let before: HashSet<_> = db
        .load_all_canonical_ids_in_sessions()?
        .into_iter()
        .collect();
    drop(db);

    let isolated = Config {
        kb_root: copy.to_string_lossy().into_owned(),
        ..cfg.clone()
    };
    let build = run_build(
        &isolated,
        copy,
        &BuildOptions {
            quiet: true,
            ..Default::default()
        },
    )
    .map_err(|_| {
        anyhow::anyhow!("isolated build failed; check sources, parsing and removal safeguards")
    })?;
    let lint = run_lint(copy)?;
    let (db, schema_after) = inspect(copy)?;
    ensure!(
        schema_after == SCHEMA_VERSION,
        "rehearsal did not upgrade the schema"
    );
    let after: HashSet<_> = db
        .load_all_canonical_ids_in_sessions()?
        .into_iter()
        .collect();
    let excluded: HashSet<_> = db
        .load_file_cache()?
        .into_values()
        .flat_map(|f| f.excluded_ids)
        .collect();
    let removed = before.difference(&after).count();
    let removed_excluded = before
        .difference(&after)
        .filter(|id| excluded.contains(*id))
        .count();
    let report = UpgradeCheck {
        migration_required: schema_before != SCHEMA_VERSION,
        schema_before,
        schema_target: SCHEMA_VERSION,
        sessions_before: before.len(),
        sessions_after: after.len(),
        added: after.difference(&before).count(),
        removed,
        removed_excluded,
        files_failed: build.files_failed,
        warnings: build.warnings.len(),
        leak_count: lint.leak_count,
        structural_errors: lint.structural_errors,
        io_errors: lint.io_errors,
        ready: build.files_failed == 0
            && build.warnings.is_empty()
            && removed == removed_excluded
            && lint.leak_count + lint.structural_errors + lint.io_errors == 0,
    };
    drop(db);
    rehearsal.close()?;
    Ok(report)
}
