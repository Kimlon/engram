//! Local facts for the explicitly selected project. Never run project scripts,
//! follow an artifact outside the root, or treat missing tools as success.
use crate::{bindings, config::Config, redact::Redactor};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    File(String),
    Commit(String),
    Version(String),
}

impl Check {
    pub fn validate(&self) -> Result<()> {
        let value = match self {
            Self::File(v) => {
                ensure!(
                    v.len() <= 512
                        && !v.contains(['\\', ':'])
                        && Path::new(v)
                            .components()
                            .all(|c| matches!(c, Component::Normal(_))),
                    "use a project-relative file without parent directories"
                );
                v
            }
            Self::Commit(v) => {
                ensure!(
                    (7..=40).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_hexdigit()),
                    "expected a commit hash (7 to 40 hex digits)"
                );
                v
            }
            Self::Version(v) => {
                ensure!(version_value(v), "expected a project version");
                v
            }
        };
        ensure!(
            !value.trim().is_empty()
                && !value.chars().any(char::is_control)
                && Redactor::scan(value).is_empty(),
            "invalid memory check"
        );
        Ok(())
    }

    pub fn verify(&self, cfg: &Config, cwd: &str) -> Option<bool> {
        self.validate().ok()?;
        let dir = project(cfg, cwd)?;
        match self {
            Self::File(f) => match dir.join(f).canonicalize() {
                Ok(p) if p.starts_with(&dir) => Some(p.is_file()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
                _ => None,
            },
            Self::Commit(id) => {
                let result = git(&dir)?
                    .args(["merge-base", "--is-ancestor", id, "HEAD"])
                    .status()
                    .ok()?;
                match result.code()? {
                    0 => Some(true),
                    1 => Some(false),
                    _ => None,
                }
            }
            Self::Version(v) => Some(manifest(&dir)?.1 == *v),
        }
    }
}

pub(crate) const MAX_PROJECT_BYTES: u64 = 256 * 1024;

pub(crate) enum ProjectText {
    File(String),
    // A rule proposal can create a missing file, but not a directory.
    Missing { parent_exists: bool },
    Unavailable,
}

/// Validated project-relative pointer shared by rule proposals and enforcement.
pub(crate) struct ProjectFile<'a>(&'a str);

impl<'a> ProjectFile<'a> {
    pub(crate) fn new(target: &'a str) -> Result<Self> {
        Check::File(target.to_owned()).validate()?;
        ensure!(
            target
                .split('/')
                .all(|s| !s.is_empty() && !s.ends_with([' ', '.'])),
            "invalid project-relative file"
        );
        Ok(Self(target))
    }

    pub(crate) fn read(self, root: &Path) -> Result<ProjectText> {
        if !root.is_absolute() {
            return Ok(ProjectText::Unavailable);
        }
        let Ok(meta) = fs::symlink_metadata(root) else {
            return Ok(ProjectText::Unavailable);
        };
        ensure_no_link(&meta)?;
        if !meta.is_dir() {
            return Ok(ProjectText::Unavailable);
        }
        let mut path = root.to_owned();
        let mut parts = self.0.split('/').peekable();
        while let Some(part) = parts.next() {
            path.push(part);
            let last = parts.peek().is_none();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Ok(ProjectText::Missing {
                        parent_exists: last,
                    });
                }
                Err(_) => return Ok(ProjectText::Unavailable),
            };
            ensure_no_link(&meta)?;
            if last {
                return Ok(
                    read_file(&path, &meta).map_or(ProjectText::Unavailable, ProjectText::File)
                );
            }
            if !meta.is_dir() {
                break;
            }
        }
        Ok(ProjectText::Unavailable)
    }
}

fn ensure_no_link(meta: &fs::Metadata) -> Result<()> {
    ensure!(
        !meta.is_symlink(),
        "project target traverses a symbolic link"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Junctions can redirect a directory without being a symlink.
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "project target traverses a reparse point"
        );
    }
    Ok(())
}

fn read_file(path: &Path, meta: &fs::Metadata) -> Option<String> {
    if !meta.is_file() || meta.len() > MAX_PROJECT_BYTES {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = file.metadata().ok()?;
        if (opened.dev(), opened.ino()) != (meta.dev(), meta.ino()) {
            return None;
        }
    }
    let mut text = String::new();
    let n = file
        .take(MAX_PROJECT_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (n as u64 == meta.len() && !text.lines().any(|line| line.contains(['\0', '\r'])))
        .then_some(text)
}

fn project(cfg: &Config, cwd: &str) -> Option<PathBuf> {
    let dir = PathBuf::from(bindings::directory(cfg, cwd).ok()?)
        .canonicalize()
        .ok()?;
    dir.is_dir().then_some(dir)
}

fn version_value(v: &str) -> bool {
    v.len() <= 64
        && v.starts_with(|c: char| c.is_ascii_digit())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
}

fn manifest(dir: &Path) -> Option<(&'static str, String)> {
    for name in ["Cargo.toml", "package.json", "pyproject.toml"] {
        let path = dir.join(name);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 256 * 1024 {
            continue;
        }
        let s = fs::read_to_string(path).ok()?;
        let value = if name == "package.json" {
            serde_json::from_str::<serde_json::Value>(&s).ok()?["version"]
                .as_str()?
                .to_owned()
        } else {
            // Only simple, literal package versions. No manifest evaluation.
            let section = if name == "Cargo.toml" {
                "[package]"
            } else {
                "[project]"
            };
            let mut lines = s.lines().map(str::trim);
            lines.find(|line| *line == section)?;
            lines
                .take_while(|line| !line.starts_with('['))
                .find_map(|line| {
                    let (key, raw) = line.split_once('=')?;
                    if key.trim() != "version" {
                        return None;
                    }
                    let raw = raw.split('#').next()?.trim();
                    let q = raw.chars().next()?;
                    if !matches!(q, '"' | '\'') {
                        return None;
                    }
                    Some(raw.strip_prefix(q)?.strip_suffix(q)?.to_owned())
                })?
        };
        if version_value(&value) && Redactor::scan(&value).is_empty() {
            return Some((name, value));
        }
    }
    None
}

pub(crate) fn git(dir: &Path) -> Option<Command> {
    if !dir.join(".git").exists() {
        return None;
    }
    let mut c = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            c.env_remove(key);
        }
    }
    c.current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    Some(c)
}

fn git_status(dir: &Path) -> Option<usize> {
    // Even a status check can invoke an external clean filter. Disable these
    // for this subprocess only. Never recurse into submodules.
    let keys = git(dir)?
        .args([
            "config",
            "--name-only",
            "--get-regexp",
            r"^filter\..*\.(process|clean)$",
        ])
        .output()
        .ok()?;
    if !matches!(keys.status.code(), Some(0 | 1)) {
        return None;
    }
    let mut cmd = git(dir)?;
    for key in std::str::from_utf8(&keys.stdout).ok()?.lines() {
        if !key.starts_with("filter.") || key.contains('=') || key.chars().any(char::is_control) {
            return None;
        }
        cmd.arg("-c").arg(format!("{key}="));
    }
    let out = cmd
        .args([
            "status",
            "--porcelain=v1",
            "--no-renames",
            "--ignore-submodules=all",
            "--untracked-files=normal",
        ])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| out.stdout.iter().filter(|b| **b == b'\n').count())
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub manifest: Option<&'static str>,
    pub version: Option<String>,
    pub head: Option<String>,
    pub changed_entries: Option<usize>,
}

impl Snapshot {
    pub fn render(&self) -> String {
        let mut parts = Vec::new();
        if let (Some(name), Some(v)) = (self.manifest, &self.version) {
            parts.push(format!("{name} {v}"))
        }
        if let Some(h) = &self.head {
            parts.push(format!("Git {h}"))
        }
        if let Some(n) = self.changed_entries {
            parts.push(format!("工作区变更 {n} 项"))
        }
        format!("本地核对 · {}\n", parts.join(" · "))
    }
}

pub fn snapshot(cfg: &Config, cwd: &str) -> Option<Snapshot> {
    let dir = project(cfg, cwd)?;
    let (manifest, version) = manifest(&dir).unzip();
    let head = git(&dir)
        .and_then(|mut cmd| {
            cmd.args(["rev-parse", "--verify", "--short=12", "HEAD"])
                .output()
                .ok()
        })
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|h| (12..=64).contains(&h.len()) && h.bytes().all(|c| c.is_ascii_hexdigit()));
    let changed_entries = git_status(&dir);
    (version.is_some() || head.is_some() || changed_entries.is_some()).then_some(Snapshot {
        manifest,
        version,
        head,
        changed_entries,
    })
}
