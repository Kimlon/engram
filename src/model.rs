use crate::config::GateConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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
}

fn default_source_priority() -> u8 {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Artifact {
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Conclusion {
    pub kind: String,
    pub text: String,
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
    pub start: f64,
    pub end: f64,
    pub msgs: usize,
    pub tokens: usize,
    pub tags: Vec<String>,
    pub wiki_pages: Vec<String>,
    pub conclusions: Vec<Conclusion>,
    pub match_field: String,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_location: Option<String>,
    pub raw_path: String,
    pub matched_terms: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildSummary {
    pub elapsed_ms: u128,
    pub sources_found: usize,
    pub files_total: usize,
    pub files_parsed: usize,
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
