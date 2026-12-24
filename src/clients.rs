//! Read-only checks for installed Skill copies. Compare the MCP process
//! actually queried by a caller, never launch another process as a proxy.
use anyhow::{Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read},
    path::Path,
};

pub const FILES: [(&str, &str); 3] = [
    ("SKILL.md", include_str!("../SKILL.md")),
    (
        "references/clients.md",
        include_str!("../references/clients.md"),
    ),
    (
        "references/commands.md",
        include_str!("../references/commands.md"),
    ),
];

pub fn bundle() -> String {
    let mut hash = Sha256::new();
    for (path, contents) in FILES {
        hash.update(path);
        hash.update([0]);
        hash.update(contents);
        hash.update([0]);
    }
    hex::encode(hash.finalize())[..32].to_owned()
}

fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("expected regular Skill file"));
    }
    let mut contents = Vec::new();
    fs::File::open(path)?
        .take(1024 * 1024)
        .read_to_end(&mut contents)?;
    Ok(contents)
}

fn inspect(path: &Path) -> Value {
    let mut files = serde_json::Map::new();
    let mut version = None;
    for (name, expected) in FILES {
        let state = match read_file(&path.join(name)) {
            Ok(bytes) => {
                if name == "SKILL.md" {
                    // Never echo arbitrary front matter or untrusted file contents.
                    version = std::str::from_utf8(&bytes)
                        .ok()
                        .and_then(|s| {
                            s.lines()
                                .take(12)
                                .find_map(|line| line.strip_prefix("version:"))
                        })
                        .map(str::trim)
                        .filter(|s| {
                            s.len() <= 48
                                && s.starts_with(|c: char| c.is_ascii_digit())
                                && s.bytes()
                                    .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c))
                                && crate::redact::Redactor::scan(s).is_empty()
                        })
                        .map(str::to_owned);
                }
                if bytes == expected.as_bytes() {
                    "match"
                } else {
                    "drift"
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => "missing",
            Err(_) => "unreadable",
        };
        files.insert(name.to_owned(), json!(state));
    }
    let status = if files.values().all(|v| v == "match") {
        "match"
    } else if files.values().all(|v| v == "missing") {
        "missing"
    } else if files.values().any(|v| v == "unreadable") {
        "unreadable"
    } else {
        "drift"
    };
    json!({"status":status,"version":version,"files":files})
}

pub fn report(
    home: Option<&Path>,
    mcp_version: Option<&str>,
    mcp_bundle: Option<&str>,
) -> Result<Value> {
    let explicit = home.is_some();
    let home = home
        .map(Path::to_path_buf)
        .or_else(dirs::home_dir)
        .context("missing home directory")?;
    let mut skills = serde_json::Map::new();
    for agent in [
        "codex",
        "claude",
        "gemini",
        "gemini_config",
        "workbuddy",
        "codebuddy",
        "dsh",
    ] {
        let dir = match agent {
            "gemini_config" => home.join(".gemini/config"),
            "dsh" if !explicit => crate::config::dsh_home(&home),
            "codex" if !explicit => std::env::var_os("CODEX_HOME")
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| home.join(".codex")),
            _ => home.join(format!(".{agent}")),
        };
        skills.insert(agent.to_owned(), inspect(&dir.join("skills/engram")));
    }
    let version = env!("CARGO_PKG_VERSION");
    let current = bundle();
    let mcp = match (mcp_version, mcp_bundle) {
        (None, _) => "unknown",
        (Some(v), _) if v != version => "drift",
        (_, None) => "version_only",
        (_, Some(b)) if b == current => "match",
        _ => "drift",
    };
    Ok(json!({"cli_version":version,"skill_bundle":current,"mcp":mcp,"skills":skills}))
}
