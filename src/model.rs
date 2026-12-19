use crate::config::GateConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Positions refer to the already filtered role arrays. No message body is
/// copied into the timeline; it follows the same redaction path as search.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Prompt,
    Assistant,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Assistant => "assistant",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Unknown,
    Commentary,
    FinalAnswer,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Turn {
    pub role: Role,
    pub index: usize,
    pub ts: Option<f64>,
    pub phase: Phase,
}

impl Turn {
    pub fn prompt(index: usize, ts: Option<f64>) -> Self {
        Self {
            role: Role::Prompt,
            index,
            ts,
            phase: Phase::Unknown,
        }
    }

    pub fn assistant(index: usize, ts: Option<f64>) -> Self {
        Self {
            role: Role::Assistant,
            ..Self::prompt(index, ts)
        }
    }

    pub fn with_phase(mut self, phase: Option<&str>) -> Self {
        self.phase = match phase {
            Some("final_answer" | "final") => Phase::FinalAnswer,
            Some("commentary") => Phase::Commentary,
            _ => Phase::Unknown,
        };
        self
    }

    pub fn label(self) -> &'static str {
        self.role.label()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawSession {
    pub id: String,
    pub title: String,
    pub title_src: String,
    pub cwd: String,
    pub start: f64,
    pub end: f64,
    pub msgs: usize,
    pub prompts: Vec<String>,
    pub asst: Vec<String>,
    pub agent: String,
    pub path: String,
    pub bytes: u64,
    #[serde(default = "default_source_priority")]
    pub source_priority: u8,
    #[serde(default)]
    pub timeline: Vec<Turn>,
    #[serde(default)]
    pub truncated_messages: usize,
    #[serde(default)]
    pub unsupported_messages: usize,
}

impl RawSession {
    pub fn with_timeline(mut self, timeline: Vec<Turn>) -> Self {
        self.timeline = timeline;
        self
    }
}

fn default_source_priority() -> u8 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Artifact {
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Conclusion {
    pub kind: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Turn>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanSession {
    pub canonical_id: String,
    pub id: String,
    pub title: String,
    pub title_src: String,
    pub cwd: String,
    pub start: f64,
    pub end: f64,
    pub msgs: usize,
    pub prompts: Vec<String>,
    pub asst: Vec<String>,
    pub agent: String,
    pub source_path: String,
    pub raw_chars: usize,
    pub tokens: usize,
    pub conclusions: Vec<Conclusion>,
    pub artifacts: Vec<Artifact>,
    pub tags: Vec<String>,
    pub entities: Vec<String>,
    pub content_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopicPageMeta {
    pub slug: String,
    pub title: String,
    pub file_path: String,
    pub sessions: Vec<String>,
    pub related_topics: Vec<String>,
    pub payload_chars: usize,
    pub payload_tokens: usize,
    pub covered_chars: usize,
    pub covered_tokens: usize,
    pub read_hint: String,
    pub is_archive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateState {
    #[serde(deserialize_with = "deserialize_gate_status")]
    pub status: String,
    pub checked_at: String,
    pub sessions: usize,
    pub pages: usize,
    pub raw_tokens: usize,
    pub page_tokens: usize,
    pub median_session_tokens: usize,
    pub median_page_tokens: usize,
    pub compression: f64,
    pub effective_compression: f64,
    pub payoff: f64,
    pub page_payoff: f64,
    pub overhead_tokens: usize,
    pub thresholds: GateConfig,
    pub reason: String,
}

fn deserialize_gate_status<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let status = String::deserialize(de)?;
    match status.as_str() {
        "active" | "dormant" => Ok(status),
        _ => Err(serde::de::Error::custom("expected active or dormant")),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityGraph {
    pub built_at: String,
    pub nodes: HashMap<String, usize>,
    pub edges: Vec<GraphEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphEdge {
    pub source: String,
    pub target: String,
    pub weight: usize,
    pub sessions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub tier: u8,
    pub score: f64,
    pub bm25: f64,
    pub recency_boost: f64,
    pub cwd_boost: f64,
    pub id: String,
    pub canonical_id: String,
    pub agent: String,
    pub title: String,
    pub cwd: String,
    /// Present only for a manual workspace. An empty value means no source directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_cwd: Option<String>,
    pub start: f64,
    pub end: f64,
    pub msgs: usize,
    pub tokens: usize,
    pub tags: Vec<String>,
    pub wiki_pages: Vec<String>,
    pub conclusions: Vec<Conclusion>,
    pub match_field: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub also_in_other_role: bool,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_location: Option<String>,
    /// A message position with a checksum for use with show --at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub raw_path: String,
    pub matched_terms: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SourceHealth {
    pub sessions: usize,
    pub prompt_only: usize,
    pub missing_cwd: usize,
    #[serde(default)]
    pub unassigned: usize,
    #[serde(default)]
    pub general: usize,
    #[serde(default)]
    pub workspace_overrides: usize,
    pub timeline_unknown: usize,
    pub truncated_messages: usize,
    pub unsupported_messages: usize,
    pub excluded_sessions: usize,
    pub empty_files: usize,
    pub oversized_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildSummary {
    pub elapsed_ms: u128,
    /// Non-overlapping wall time. Stages not run (e.g. a clean refresh) are absent.
    #[serde(default)]
    pub timings_ms: std::collections::BTreeMap<String, u128>,
    pub sources_found: usize,
    pub files_total: usize,
    pub files_parsed: usize,
    /// Changed logs whose verified prefix did not need decoding again.
    #[serde(default)]
    pub files_appended: usize,
    #[serde(default)]
    pub jsonl_bytes_reused: u64,
    /// Actual insert, update and delete counts for source_records.
    #[serde(default)]
    pub source_record_changes: usize,
    /// Verified prefix bytes skipped by the secret pattern scanner, still read and hashed.
    #[serde(default)]
    pub secret_scan_bytes_reused: u64,
    pub files_skipped_cached: usize,
    pub files_failed: usize,
    pub sessions_total: usize,
    pub sessions_upserted: usize,
    pub sessions_deleted: usize,
    pub topic_pages: usize,
    pub archive_pages: usize,
    pub graph_edges: usize,
    pub secrets_masked: usize,
    pub warnings: Vec<String>,
    pub gate: GateState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LintIssue {
    pub file: String,
    pub severity: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LintReport {
    pub files_checked: usize,
    pub db_rows_checked: usize,
    pub leak_count: usize,
    pub structural_errors: usize,
    pub io_errors: usize,
    pub issues: Vec<LintIssue>,
}

/// Tied to a single source record by the file-cache transaction. No raw messages.
#[derive(Debug, Clone)]
pub struct JsonlCursor {
    pub offset: u64,
    pub prefix_sha256: String,
}
