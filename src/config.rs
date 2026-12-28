use crate::redact::REDACT_RULES_VERSION;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub const INDEX_RULES_VERSION: &str = "3";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceConfig {
    #[serde(default = "default_generic_agent")]
    pub agent: String,
    pub root: String,
}

fn default_generic_agent() -> String {
    "generic".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateConfig {
    #[serde(default = "default_min_sessions")]
    pub min_sessions: usize,
    #[serde(default = "default_min_compression")]
    pub min_compression: f64,
    #[serde(default = "default_min_payoff")]
    pub min_payoff: f64,
    #[serde(default = "default_overhead_tokens")]
    pub overhead_tokens: usize,
}

fn default_min_sessions() -> usize {
    20
}
fn default_min_compression() -> f64 {
    8.0
}
fn default_min_payoff() -> f64 {
    1.0
}
fn default_overhead_tokens() -> usize {
    900
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            min_sessions: default_min_sessions(),
            min_compression: default_min_compression(),
            min_payoff: default_min_payoff(),
            overhead_tokens: default_overhead_tokens(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadHintConfig {
    #[serde(default = "default_max_page_tokens")]
    pub max_page_tokens: usize,
    #[serde(default = "default_read_ratio")]
    pub read_ratio: f64,
    #[serde(default = "default_dilute_sessions")]
    pub dilute_sessions: usize,
    #[serde(default = "default_dilute_tokens")]
    pub dilute_tokens: usize,
}

fn default_max_page_tokens() -> usize {
    6000
}
fn default_read_ratio() -> f64 {
    1.5
}
fn default_dilute_sessions() -> usize {
    12
}
fn default_dilute_tokens() -> usize {
    2500
}

impl Default for ReadHintConfig {
    fn default() -> Self {
        Self {
            max_page_tokens: default_max_page_tokens(),
            read_ratio: default_read_ratio(),
            dilute_sessions: default_dilute_sessions(),
            dilute_tokens: default_dilute_tokens(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterConfig {
    #[serde(default = "default_max_topics")]
    pub max_topics: usize,
    #[serde(default = "default_min_sessions_per_topic")]
    pub min_sessions_per_topic: usize,
    #[serde(default = "default_max_topics_per_session")]
    pub max_topics_per_session: usize,
    #[serde(default = "default_max_topic_df_ratio")]
    pub max_topic_df_ratio: f64,
}

fn default_max_topics() -> usize {
    80
}
fn default_min_sessions_per_topic() -> usize {
    2
}
fn default_max_topics_per_session() -> usize {
    3
}
fn default_max_topic_df_ratio() -> f64 {
    0.35
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            max_topics: default_max_topics(),
            min_sessions_per_topic: default_min_sessions_per_topic(),
            max_topics_per_session: default_max_topics_per_session(),
            max_topic_df_ratio: default_max_topic_df_ratio(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_kb_root")]
    pub kb_root: String,
    #[serde(default)]
    pub sources: Vec<SourceConfig>,
    #[serde(default)]
    pub sources_only: bool,
    /// Archived Codex threads are opt-in, even when other defaults are enabled.
    #[serde(default)]
    pub codex_archived_sessions: bool,
    #[serde(default)]
    pub domain_words: Vec<String>,
    #[serde(default)]
    pub synonyms: Vec<Vec<String>>,
    /// Query-time names for explicit workspace roots. No index rebuild needed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workspace_aliases: BTreeMap<String, Vec<String>>,
    /// Restrict Git history queries to the selected checkout.
    #[serde(default)]
    pub worktree_only: bool,
    #[serde(default)]
    pub gate: GateConfig,
    #[serde(default)]
    pub read_hint: ReadHintConfig,
    #[serde(default)]
    pub clustering: ClusterConfig,
}

fn default_kb_root() -> String {
    "~/engram-kb".to_string()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            kb_root: default_kb_root(),
            sources: Vec::new(),
            sources_only: false,
            codex_archived_sessions: false,
            domain_words: Vec::new(),
            synonyms: Vec::new(),
            workspace_aliases: BTreeMap::new(),
            worktree_only: false,
            gate: GateConfig::default(),
            read_hint: ReadHintConfig::default(),
            clustering: ClusterConfig::default(),
        }
    }
}

impl Config {
    pub fn default_config_path() -> PathBuf {
        if let Ok(p) = env::var("ENGRAM_CONFIG") {
            if !p.trim().is_empty() {
                return expand_tilde(&p);
            }
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".engram")
            .join("config.json")
    }

    /// Load config. When an explicit `--config` path or non-empty `ENGRAM_CONFIG` env var is passed
    /// and `allow_missing_explicit` is false, a missing file returns an error instead of silently
    /// falling back to global discovery.
    /// `ENGRAM_KB` only applies when no explicit config path was passed (explicit `--kb`
    /// always overrides via `kb_dir`).
    pub fn load_with_mode(path: Option<&Path>, allow_missing_explicit: bool) -> Result<Self> {
        let env_cfg = env::var("ENGRAM_CONFIG")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let is_explicit = path.is_some() || env_cfg.is_some();
        let cfg_path = match path {
            Some(p) => expand_tilde(&p.to_string_lossy()),
            None => match env_cfg {
                Some(ref p) => expand_tilde(p),
                None => Self::default_config_path(),
            },
        };
        let mut cfg = if cfg_path.exists() {
            let text = fs::read_to_string(&cfg_path)
                .with_context(|| format!("failed to read config at {}", cfg_path.display()))?;
            serde_json::from_str::<Config>(&text).map_err(|e| {
                anyhow::anyhow!(
                    "invalid JSON in config at {} (line {}, col {})",
                    cfg_path.display(),
                    e.line(),
                    e.column()
                )
            })?
        } else if is_explicit && !allow_missing_explicit {
            bail!(
                "explicit config file does not exist: {} (pass valid --config / ENGRAM_CONFIG or run `engram init --config {}` to create it)",
                cfg_path.display(),
                cfg_path.display()
            );
        } else {
            Config::default()
        };
        if !is_explicit {
            if let Ok(kb) = env::var("ENGRAM_KB") {
                if !kb.trim().is_empty() {
                    cfg.kb_root = kb;
                }
            }
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: Option<&Path>) -> Result<Self> {
        Self::load_with_mode(path, false)
    }

    /// A per-request restriction must never turn into a global or segment search.
    pub fn restrict_to_worktree(&mut self, cwd: &str) -> Result<()> {
        let path = cwd.trim().replace('\\', "/");
        if workspace_root(&path).is_none()
            && !matches!(path.as_str(), "." | "..")
            && !path.starts_with("./")
            && !path.starts_with("../")
        {
            bail!("--worktree-only requires --cwd with a directory path");
        }
        self.worktree_only = true;
        Ok(())
    }

    pub fn validate(&mut self) -> Result<()> {
        if self.kb_root.trim().is_empty() {
            self.kb_root = default_kb_root();
        }
        let mut aliases = HashSet::new();
        for (name, roots) in &self.workspace_aliases {
            if name.trim().is_empty()
                || name.trim() != name
                || matches!(name.as_str(), "." | ".." | "~")
                || matches!(name.as_bytes(), [drive, b':'] if drive.is_ascii_alphabetic())
                || name.contains(['/', '\\', '\0'])
                || !aliases.insert(name.to_ascii_lowercase())
            {
                bail!("invalid config: workspace_aliases keys must be unique non-empty names, not paths");
            }
            if roots.is_empty() || roots.iter().any(|root| workspace_root(root).is_none()) {
                bail!("invalid config: workspace_aliases entries require absolute directories or ~/ paths");
            }
        }
        if !self.gate.min_compression.is_finite() || self.gate.min_compression < 0.0 {
            bail!("invalid config: gate.min_compression must be finite and >= 0");
        }
        if !self.gate.min_payoff.is_finite() || self.gate.min_payoff < 0.0 {
            bail!("invalid config: gate.min_payoff must be finite and >= 0");
        }
        if !self.read_hint.read_ratio.is_finite() || self.read_hint.read_ratio < 0.0 {
            bail!("invalid config: read_hint.read_ratio must be finite and >= 0");
        }
        if self.clustering.max_topics == 0 {
            bail!("invalid config: clustering.max_topics must be >= 1");
        }
        if self.clustering.min_sessions_per_topic == 0 {
            bail!("invalid config: clustering.min_sessions_per_topic must be >= 1");
        }
        if self.clustering.max_topics_per_session == 0 {
            bail!("invalid config: clustering.max_topics_per_session must be >= 1");
        }
        if !self.clustering.max_topic_df_ratio.is_finite()
            || self.clustering.max_topic_df_ratio <= 0.0
            || self.clustering.max_topic_df_ratio > 1.0
        {
            bail!("invalid config: clustering.max_topic_df_ratio must be in (0, 1]");
        }
        Ok(())
    }

    pub fn save(&self, path: Option<&Path>) -> Result<PathBuf> {
        let cfg_path = match path {
            Some(p) => expand_tilde(&p.to_string_lossy()),
            None => Self::default_config_path(),
        };
        if let Some(parent) = cfg_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self)?;
        let fname = cfg_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("config.json");
        let tmp = cfg_path.with_file_name(format!(".{fname}.engram-tmp.{}", std::process::id()));
        fs::write(&tmp, &body)?;
        fs::rename(&tmp, &cfg_path)?;
        Ok(cfg_path)
    }

    pub fn kb_dir(&self, override_kb: Option<&Path>) -> PathBuf {
        let raw = match override_kb {
            Some(p) => expand_tilde(&p.to_string_lossy()),
            None => expand_tilde(&self.kb_root),
        };
        abs_path(&raw)
    }

    /// Stable hash of all config fields & rules versions that affect indexing, clustering, wiki, or gate.
    pub fn pipeline_fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(b"pipeline-");
        h.update(INDEX_RULES_VERSION.as_bytes());
        h.update(b"-redact-");
        h.update(REDACT_RULES_VERSION.as_bytes());
        if let Ok(j) = serde_json::to_string(&(
            &self.domain_words,
            &self.synonyms,
            &self.gate,
            &self.read_hint,
            &self.clustering,
        )) {
            h.update(j.as_bytes());
        }
        hex::encode(h.finalize())[..16].to_string()
    }

    /// Stable hash of tokenizer-affecting configuration & indexing rules for clustering term caching.
    pub fn tokenizer_fingerprint(&self) -> String {
        let mut h = Sha256::new();
        // Rebuild FTS and clustering terms after a segmenter change, while
        // retaining the cleaned source records and their content hashes.
        h.update(b"tok-jieba-0.12-");
        h.update(INDEX_RULES_VERSION.as_bytes());
        if let Ok(j) = serde_json::to_string(&self.domain_words) {
            h.update(j.as_bytes());
        }
        hex::encode(h.finalize())[..16].to_string()
    }
}

/// Compare archived paths lexically. A project can be offline or on another OS.
/// A trailing slash makes prefix matching respect directory boundaries.
pub(crate) fn workspace_root(path: &str) -> Option<String> {
    if path.contains('\0') {
        return None;
    }
    let path = expand_tilde(&path.trim().replace('\\', "/"));
    let mut path = path.to_str()?.replace('\\', "/");
    let (prefix, protected) = if path.starts_with("//") {
        ("//", 2) // UNC server and share
    } else if path.starts_with('/') {
        ("/", 0)
    } else if matches!(path.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic()) {
        ("", 1) // Windows drive
    } else {
        return None;
    };
    if protected > 0 {
        path.make_ascii_lowercase();
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.len() <= protected => return None,
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    if parts.len() < protected {
        return None;
    }
    let mut root = format!("{prefix}{}", parts.join("/"));
    if !root.ends_with('/') {
        root.push('/');
    }
    Some(root)
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

pub fn dsh_home(home: &Path) -> PathBuf {
    env::var("DSH_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| abs_path(&expand_tilde(&s)))
        .unwrap_or_else(|| home.join(".dsh"))
}

pub fn abs_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    }
}
