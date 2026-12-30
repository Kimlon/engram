use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use engram::adapters;
use engram::builder::{self, BuildOptions, KbReadLock};
use engram::config::{abs_path, Config, SourceConfig};
use engram::db::Database;
use engram::model::Role;
use engram::recall::{
    self, enforce_token_budget, gate_for_read, load_gate, read_topic_page, show_session_with_query,
    GateCheck, SearchOptions,
};
use engram::{efficiency, mcp};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

mod bench_quality;
mod dsh_install;
mod eval;
mod memory_cli;
mod privacy_cli;
mod workspace_cli;

#[derive(clap::Args)]
struct Measurement {
    /// Return JSON with the rendered text, fingerprint and estimated token costs
    #[arg(long)]
    measure: bool,
    /// Omit repeated text only if its scoped fingerprint still matches (implies --measure)
    #[arg(long)]
    if_known: Option<String>,
}

impl Measurement {
    fn requested(&self) -> Result<bool> {
        if let Some(known) = &self.if_known {
            efficiency::validate_known(known)?;
        }
        Ok(self.measure || self.if_known.is_some())
    }
}

#[derive(Parser)]
#[command(
    name = "engram",
    version,
    about = "Engram — Zero-LLM local conversation memory archive, SQLite FTS5 BM25 recall engine, and MCP server"
)]
struct Cli {
    /// Path to config.json (default: ~/.engram/config.json)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Override knowledge base root directory (default from config: ~/engram-kb)
    #[arg(long, global = true)]
    kb: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(clap::Args)]
struct EvidenceArgs {
    /// Workspace root or configured alias (default: current directory)
    #[arg(long, default_value = ".")]
    cwd: String,
    /// Limit history to this checkout (requires a directory, not an alias)
    #[arg(long)]
    worktree_only: bool,
    /// Time range filter e.g. 30d, 2w, 6m, 2026-01-01
    #[arg(long)]
    since: Option<String>,
    /// Filter by client agent name
    #[arg(long)]
    agent: Option<String>,
    /// Continue from a previous page using the same search conditions and view.
    #[arg(long)]
    cursor: Option<recall::DecisionCursor>,
    /// Estimated text budget (normally 2000, 6000 with --deep, capped at 12000)
    #[arg(long)]
    max_tokens: Option<usize>,
    /// Bypass the dormant gate only when explicitly requested
    #[arg(long)]
    force_gate: bool,
    /// Emit machine-readable JSON
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
#[group(multiple = false, conflicts_with_all = ["state", "view", "since_last", "cursor", "max_tokens", "profile", "reason", "summary", "item", "show_ids", "compact", "query", "all_terms", "any_term"])]
struct InboxActions {
    /// Mark this item as personally checked. This leaves the historical evidence intact.
    #[arg(long, value_name = "ID")]
    check: Option<recall::InboxId>,
    /// Snooze this item until the time given by --until.
    #[arg(long, value_name = "ID", requires = "until")]
    later: Option<recall::InboxId>,
    /// Ignore this item.
    #[arg(long, value_name = "ID")]
    ignore: Option<recall::InboxId>,
    /// Remove this item's personal mark.
    #[arg(long, value_name = "ID")]
    clear: Option<recall::InboxId>,
    /// Undo the last change to this item's personal mark.
    #[arg(long, value_name = "ID")]
    undo: Option<recall::InboxId>,
    /// Save a checkpoint for the entire current project window, across all pages.
    #[arg(long)]
    checkpoint: bool,
    /// Undo the last checkpoint for the same project and filters.
    #[arg(long)]
    undo_checkpoint: bool,
}

impl InboxActions {
    fn change(
        self,
        until: Option<recall::SnoozeUntil>,
    ) -> Option<(recall::InboxId, recall::InboxChange)> {
        use recall::InboxChange::{Check, Clear, Ignore, Later, Undo};
        self.check
            .map(|id| (id, Check))
            .or_else(|| self.later.zip(until).map(|(id, time)| (id, Later(time))))
            .or_else(|| self.ignore.map(|id| (id, Ignore)))
            .or_else(|| self.clear.map(|id| (id, Clear)))
            .or_else(|| self.undo.map(|id| (id, Undo)))
    }
}

enum EvidenceView {
    Decisions {
        query: String,
        view: recall::DecisionView,
        before: Option<String>,
    },
    Inbox {
        filter: recall::InboxFilter,
        profile: bool,
    },
    UpdateInbox {
        id: recall::InboxId,
        change: recall::InboxChange,
        catch_up: bool,
    },
    Checkpoint {
        undo: bool,
    },
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize config, probe local AI clients, and build the archive
    Init {
        /// Skip initial build after writing config
        #[arg(long)]
        no_build: bool,
        /// Emit machine-readable JSON only
        #[arg(long)]
        json: bool,
    },
    /// Install embedded Skill + merge MCP config for WorkBuddy, CodeBuddy or DeepSeek Harness
    Install {
        /// Target: workbuddy | codebuddy | dsh (deepseek-harness) | all (WorkBuddy + CodeBuddy)
        #[arg(default_value = "workbuddy")]
        target: String,
        /// Override home directory (useful for isolated testing)
        #[arg(long)]
        home: Option<PathBuf>,
        /// Skip writing SKILL.md and references/
        #[arg(long)]
        no_skill: bool,
        /// Skip writing the client's MCP configuration
        #[arg(long)]
        no_mcp: bool,
        /// Skip initial archive build
        #[arg(long)]
        no_build: bool,
        /// Preview planned changes without writing anything
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Auto-discover local AI client transcripts without writing anything
    Probe {
        #[arg(long)]
        json: bool,
    },
    /// Incrementally build or refresh SQLite FTS5 index, wiki pages, and entity graph
    Build {
        #[arg(long)]
        force: bool,
        #[arg(long)]
        quiet: bool,
        /// Allow mass deletion (>30% of cached files) when sources were intentionally removed
        #[arg(long)]
        allow_prune: bool,
        #[arg(long)]
        json: bool,
    },
    /// Back up the complete knowledge base into a new directory (JSON receipt)
    Backup { dest: PathBuf },
    /// Verify a backup and restore it into a new directory (JSON receipt)
    Restore {
        source: PathBuf,
        #[arg(long)]
        to: PathBuf,
    },
    /// Preview a build in an isolated copy and report migration changes as JSON
    UpgradeCheck,
    /// List, assign or correct local session workspaces
    Workspace {
        #[command(subcommand)]
        action: workspace_cli::Action,
        /// Emit machine-readable JSON
        #[arg(long, global = true)]
        json: bool,
    },
    /// Search conversations via SQLite FTS5 BM25 + bilingual synonym expansion
    Search {
        /// Search query (leave empty to list recent sessions)
        #[arg(default_value = "")]
        query: String,
        /// Only return matches from this speaker (requires a query)
        #[arg(long, value_enum)]
        role: Option<Role>,
        /// Time range filter e.g. 30d, 2w, 6m, 2026-01-01
        #[arg(long)]
        since: Option<String>,
        /// Filter by client agent name
        #[arg(long)]
        agent: Option<String>,
        /// Filter by workspace directory path segment
        #[arg(long)]
        cwd: Option<String>,
        /// Limit history to this checkout (requires a directory, not an alias)
        #[arg(long)]
        worktree_only: bool,
        /// Filter by exact topic or entity tag
        #[arg(long)]
        tag: Option<String>,
        /// Maximum results (default 1 for keyword previews, 6 for JSON or recent sessions, max 100)
        #[arg(long)]
        limit: Option<usize>,
        /// Pagination offset
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Estimated token budget for human-readable report (capped at 16000)
        #[arg(long, default_value_t = 4000)]
        max_tokens: usize,
        /// Disable built-in bilingual synonym expansion
        #[arg(long)]
        no_synonyms: bool,
        /// Bypass dormant gate check
        #[arg(long)]
        force_gate: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show local totals, explicitly record a lookup outcome or reset counts (JSON)
    Feedback {
        #[arg(long, value_enum, conflicts_with = "clear")]
        outcome: Option<engram::feedback::Outcome>,
        /// How many lookups were needed (defaults to one)
        #[arg(long,requires="outcome",value_parser=clap::value_parser!(u32).range(1..))]
        calls: Option<u32>,
        /// The user needed to explain previously given context again
        #[arg(long, requires = "outcome")]
        repeated: bool,
        /// Clear only the local counters
        #[arg(long)]
        clear: bool,
    },
    /// Preview or apply local exclusions and forgotten sessions (JSON)
    Privacy {
        #[command(subcommand)]
        action: privacy_cli::Action,
    },
    /// Review, confirm, change and forget long-term project memories (JSON)
    Memory(memory_cli::MemoryArgs),
    /// Check local Skill files and compare an observed engram_status result (JSON)
    Clients {
        /// Use only standard client paths under this home
        #[arg(long)]
        home: Option<PathBuf>,
        /// server_version from the client's running MCP process
        #[arg(long)]
        mcp_version: Option<String>,
        /// skill_bundle from the same engram_status
        #[arg(long, requires = "mcp_version")]
        mcp_bundle: Option<String>,
    },
    /// Replay context lookups against a read-only snapshot. Estimates only, no history stored (JSON)
    Savings {
        #[arg(long, default_value = ".")]
        cwd: String,
        /// Repeat for up to 64 lookups. Default: recent project context
        #[arg(long)]
        query: Vec<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long, default_value_t = 3)]
        limit: usize,
        #[arg(long, default_value_t = 1200)]
        max_tokens: usize,
    },
    /// Choose a single project lookup from a natural question or explicit intent
    Recall {
        /// Suggest whether to look up history without opening or refreshing the archive (JSON)
        #[arg(long,conflicts_with_all=["force_gate","measure","if_known"])]
        plan: bool,
        #[command(flatten)]
        measurement: Measurement,
        #[arg(default_value = "")]
        query: String,
        #[arg(long, default_value = ".")]
        cwd: String,
        /// Limit history to this checkout (requires a directory, not an alias)
        #[arg(long)]
        worktree_only: bool,
        #[arg(long, value_enum, default_value = "auto")]
        intent: recall::Intent,
        /// Search only this speaker's messages (requires a query and auto or search)
        #[arg(long, value_enum)]
        role: Option<Role>,
        /// Alternative wording for a weak or empty search (repeat at most twice)
        #[arg(long = "rewrite", value_name = "QUERY")]
        rewrites: Vec<String>,
        /// Estimated text budget (default 2000 for decisions, 1200 otherwise)
        #[arg(long)]
        max_tokens: Option<usize>,
        #[arg(long)]
        force_gate: bool,
        #[arg(long)]
        json: bool,
    },
    /// Resume a project from archived requests, decisions and pending checks
    Context {
        #[command(flatten)]
        measurement: Measurement,
        /// Include a cross-session handoff and check local Git and package metadata
        #[arg(long)]
        brief: bool,
        /// Optional search keywords (default: recent sessions)
        #[arg(default_value = "")]
        query: String,
        /// Workspace root or configured alias (default: current directory)
        #[arg(long, default_value = ".")]
        cwd: String,
        /// Limit history to this checkout (requires a directory, not an alias)
        #[arg(long)]
        worktree_only: bool,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        /// Number of sessions (1-8)
        #[arg(long, default_value_t = 3)]
        limit: usize,
        /// Estimated text budget (capped at 12000)
        #[arg(long, default_value_t = 1200)]
        max_tokens: usize,
        #[arg(long)]
        force_gate: bool,
        #[arg(long)]
        json: bool,
    },
    /// Trace one project's requests, decisions, corrections, commits, checks and open issues in time order. Verify historical evidence before relying on it.
    Decisions {
        /// Required topic, keywords or technical identifier
        query: String,
        #[command(flatten)]
        evidence: EvidenceArgs,
        /// Limit the timeline or overview to evidence before local midnight at the start of this date. Excludes that day. Can be combined with --since.
        #[arg(long, value_name = "YYYY-MM-DD", conflicts_with = "status")]
        before: Option<String>,
        /// Default to 12 sessions and 6000 tokens. Explicit limits take precedence.
        #[arg(long)]
        deep: bool,
        /// Group historical evidence by item and show its last reported status.
        #[arg(long)]
        status: bool,
        /// Count all seven timeline categories without quotes. Omit --overview and --by-day when reading evidence with --kind.
        #[arg(long, conflicts_with_all = ["status", "kind", "cursor"])]
        overview: bool,
        /// With --overview, count evidence from candidate sessions by local date, newest first. Date filters reselect sessions and can change the counts.
        #[arg(long, requires = "overview")]
        by_day: bool,
        /// Filter the timeline. Repeat --kind to combine request, decision, user_update, implementation, verification, pending or artifact.
        #[arg(long, conflicts_with = "status")]
        kind: Vec<recall::DecisionKind>,
        /// Number of candidate sessions (1-12, normally 6)
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=12))]
        limit: Option<u8>,
    },
    /// Review project follow-ups and manage personal marks and checkpoints.
    Inbox {
        #[command(flatten)]
        evidence: EvidenceArgs,
        /// Match a literal phrase in any evidence for the item, ignoring case (1-128 characters).
        #[arg(long)]
        query: Option<String>,
        /// Require every whitespace-separated literal in the same statement, in any order.
        #[arg(long, requires = "query")]
        all_terms: bool,
        /// Explicitly match any whitespace-separated literal. Never enabled automatically.
        #[arg(long, requires = "query", conflicts_with = "all_terms")]
        any_term: bool,
        /// Select one historical status (pending, changed, reported_done, uncertain, verified or decided).
        #[arg(long)]
        state: Option<recall::DecisionStatus>,
        /// Show active, marked, review, all or changes. Defaults to all for --query or --item, otherwise active.
        #[arg(long)]
        view: Option<recall::InboxView>,
        /// Read changes since the last checkpoint without advancing it (alias for --view changes).
        #[arg(long, conflicts_with = "view")]
        since_last: bool,
        /// Include changed sessions outside the recent window. Requires a checkpoint with session fingerprints.
        #[arg(long, conflicts_with_all = ["checkpoint","undo_checkpoint"])]
        catch_up: bool,
        /// Filter changes by new_item, new_pending, user_update, updated or due.
        #[arg(long)]
        reason: Option<recall::ChangeReason>,
        /// Page through all matching items with IDs, evidence counts and short previews.
        #[arg(long, conflicts_with_all = ["summary", "item"])]
        compact: bool,
        /// Show totals, priority follow-ups and one source per representative item.
        #[arg(long, conflicts_with = "cursor")]
        summary: bool,
        /// Read one exact item revision in chronological order, including its current personal mark.
        #[arg(long, value_name = "ID", conflicts_with = "summary")]
        item: Option<recall::InboxId>,
        /// Include item IDs in the text list. Compact lists, summaries and item histories already show them.
        #[arg(long)]
        show_ids: bool,
        /// Include read-side timings in microseconds (requires --json).
        #[arg(long, requires = "json")]
        profile: bool,
        #[command(flatten)]
        actions: InboxActions,
        /// Required with --later. Use a duration such as 7d or a future RFC3339 timestamp.
        #[arg(long, requires = "later")]
        until: Option<recall::SnoozeUntil>,
        /// Default to 64 sessions and 6000 tokens. Explicit limits take precedence.
        #[arg(long)]
        deep: bool,
        /// Recent session window (1-64, normally 24). With --catch-up also controls the database batch size.
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=64))]
        limit: Option<u8>,
    },
    /// Show a historical session with an estimated token budget and rule-based redaction
    Show {
        session_id: String,
        /// summary | conclusions | full | timeline (defaults to timeline with --at, summary otherwise)
        #[arg(long)]
        mode: Option<String>,
        /// Optional keywords to locate and show matching turns first in full or timeline mode
        #[arg(long)]
        query: Option<String>,
        /// Open a timeline reference such as "assistant #2 @ char 40" or "prompt #0 @ char 0", optionally with its ~checksum. Omit --query.
        #[arg(long, value_name = "REFERENCE")]
        at: Option<String>,
        /// Estimated token budget limit (default 1500, capped at 12000)
        #[arg(long, default_value_t = 1500)]
        max_tokens: usize,
        /// Explicitly lift CLI token cap (human inspection only)
        #[arg(long)]
        unlimited: bool,
        #[arg(long)]
        force_gate: bool,
    },
    /// List generated multi-label topic pages and their read hints
    Topics {
        #[arg(long)]
        archives: bool,
        #[arg(long)]
        json: bool,
    },
    /// Read a wiki topic page honoring its read_hint (page / either / grep)
    ReadTopic {
        topic: String,
        #[arg(long, alias = "filter-query")]
        filter: Option<String>,
        #[arg(long)]
        force_full: bool,
        /// Estimated token budget limit (default 3000, capped at 12000)
        #[arg(long, default_value_t = 3000)]
        max_tokens: usize,
        /// Explicitly lift CLI token cap (human inspection only)
        #[arg(long)]
        unlimited: bool,
        #[arg(long)]
        force_gate: bool,
    },
    /// Query the entity/topic co-occurrence graph
    Related {
        entity: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        force_gate: bool,
        #[arg(long)]
        json: bool,
    },
    /// Generate concise audit report for human or LLM review
    Report {
        #[arg(long)]
        json: bool,
    },
    /// Scan all raw/, wiki/, JSON, and SQLite tables for credential leaks and structural errors
    Lint {
        #[arg(long)]
        json: bool,
    },
    /// Show archive statistics and economic gate breakdown
    Stats {
        #[arg(long)]
        json: bool,
    },
    /// Start JSON-RPC 2.0 stdio MCP server
    Mcp,
    /// Replay local questions on the current snapshot, without refreshing it
    Eval {
        /// Private JSON suite containing questions and expected evidence
        file: PathBuf,
        /// Score project decisions, corrections, verification and citations
        #[arg(long)]
        decisions: bool,
        /// Score all available decision pages. MCP timing still covers the first page.
        #[arg(long, requires = "decisions")]
        all_pages: bool,
        /// Timed MCP passes, after warmup
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=20))]
        rounds: u8,
        /// Exit with code 1 after reporting any unmet expectation
        #[arg(long)]
        strict: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run a self-contained synthetic benchmark measuring cold build, incremental refresh, and FTS5 recall latency
    Bench {
        /// Number of synthetic sessions to generate
        #[arg(long, default_value_t = 250)]
        sessions: usize,
    },
}

fn write_stdout(s: &str) -> Result<()> {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    match handle.write_all(s.as_bytes()).and_then(|_| handle.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn writeln_stdout(s: &str) -> Result<()> {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    match writeln!(handle, "{s}").and_then(|_| handle.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // A server must start a fresh snapshot for every tool call. An offline
    // evaluation, including its nested MCP probes, is one command.
    let result = if matches!(cli.command, Commands::Mcp) {
        run(cli)
    } else {
        recall::with_worktree_snapshot(|| run(cli))
    };
    match result {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(io::stderr(), "[error] {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    // `bench` is 100% self-contained and must NOT depend on user config!
    if let Commands::Bench { sessions } = cli.command {
        return run_benchmark(sessions);
    }

    if let Commands::Clients {
        home,
        mcp_version,
        mcp_bundle,
    } = &cli.command
    {
        return print_receipt(&engram::clients::report(
            home.as_deref(),
            mcp_version.as_deref(),
            mcp_bundle.as_deref(),
        )?);
    }

    let is_init = matches!(
        cli.command,
        Commands::Init { .. } | Commands::Install { .. }
    );
    // Explicit missing `--config` fails on all commands EXCEPT `init` (prevents widening archive scope!)
    let mut cfg = Config::load_with_mode(cli.config.as_deref(), is_init)?;
    let kb_root = abs_path(&cfg.kb_dir(cli.kb.as_deref()));

    match cli.command {
        Commands::Bench { .. } | Commands::Clients { .. } => unreachable!(),
        Commands::Backup { dest } => print_receipt(&engram::maintenance::backup(&kb_root, &dest)?),
        Commands::Restore { source, to } => {
            print_receipt(&engram::maintenance::restore(&source, &to)?)
        }
        Commands::UpgradeCheck => {
            let report = engram::maintenance::check(&cfg, &kb_root)?;
            let _ = print_receipt(&report)?;
            Ok(if report.ready {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Commands::Eval {
            file,
            decisions,
            all_pages,
            rounds,
            strict,
            json,
        } => {
            if decisions {
                eval::decisions::run(&cfg, &kb_root, &file, rounds, strict, json, all_pages)
            } else {
                eval::run(&cfg, &kb_root, &file, rounds, strict, json)
            }
        }

        Commands::Init { no_build, json } => {
            if cli.kb.is_some() {
                cfg.kb_root = kb_root.to_string_lossy().to_string();
            }
            let saved = abs_path(&cfg.save(cli.config.as_deref())?);
            let build_summary = if !no_build {
                Some(builder::run_build(
                    &cfg,
                    &kb_root,
                    &BuildOptions {
                        force: false,
                        quiet: json,
                        allow_prune: false,
                    },
                )?)
            } else {
                None
            };
            let exe = match std::env::current_exe() {
                Ok(p) => p.to_string_lossy().into_owned(),
                Err(e) => {
                    let _ = writeln!(
                        io::stderr(),
                        "[warn] could not resolve absolute binary path ({e}); falling back to 'engram'"
                    );
                    "engram".to_string()
                }
            };
            let mcp_args = vec![
                "--config".to_string(),
                saved.to_string_lossy().into_owned(),
                "--kb".to_string(),
                kb_root.to_string_lossy().into_owned(),
                "mcp".to_string(),
            ];
            let mcp_snippet = serde_json::json!({
                "mcpServers": {
                    "engram": {
                        "command": exe,
                        "args": mcp_args
                    }
                }
            });
            if json {
                writeln_stdout(&serde_json::to_string_pretty(&serde_json::json!({
                    "config_path": saved,
                    "kb_root": kb_root,
                    "build": build_summary,
                    "mcp_config": mcp_snippet
                }))?)?;
            } else {
                writeln_stdout(&format!("配置已写入：{}", saved.display()))?;
                writeln_stdout(&format!("知识库目录：{}", kb_root.display()))?;
                if let Some(ref summary) = build_summary {
                    print_build_summary(summary)?;
                }
                writeln_stdout("\nMCP 配置片段（保留了当前配置与知识库绝对路径，可直接接入 Antigravity / Claude Code / Codex / Cursor）：")?;
                writeln_stdout(&serde_json::to_string_pretty(&mcp_snippet)?)?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Install {
            target,
            home,
            no_skill,
            no_mcp,
            no_build,
            dry_run,
            json,
        } => {
            if cli.kb.is_some() {
                cfg.kb_root = kb_root.to_string_lossy().to_string();
            }
            let targets: Vec<&str> = match target.to_ascii_lowercase().as_str() {
                "workbuddy" | "wb" => vec!["workbuddy"],
                "codebuddy" | "cb" | "cbc" => vec!["codebuddy"],
                "dsh" | "deepseek-harness" => vec!["dsh"],
                "all" => vec!["workbuddy", "codebuddy"],
                other => bail!(
                    "unsupported install target `{other}` (expected: workbuddy, codebuddy, dsh, or all)"
                ),
            };
            let home_dir = match home.as_deref() {
                Some(h) => abs_path(h),
                None => dirs::home_dir()
                    .ok_or_else(|| anyhow::anyhow!("cannot determine user home directory"))?,
            };
            let cfg_path = match cli.config.as_deref() {
                Some(p) => abs_path(&engram::config::expand_tilde(&p.to_string_lossy())),
                None => abs_path(&Config::default_config_path()),
            };
            let exe = std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "engram".to_string());
            let mut mcp_entry = serde_json::json!({
                "command": exe,
                "args": [
                    "--config",
                    cfg_path.to_string_lossy(),
                    "--kb",
                    kb_root.to_string_lossy(),
                    "mcp"
                ]
            });

            let is_dsh = targets == ["dsh"];
            let dsh_dir = if is_dsh && home.is_none() {
                engram::config::dsh_home(&home_dir)
            } else {
                home_dir.join(".dsh")
            };
            if is_dsh {
                mcp_entry["transport"] = "stdio".into();
                mcp_entry["serverName"] = "engram".into();
                mcp_entry["env"] = serde_json::json!({ "DSH_HOME": dsh_dir });
            }
            // Validate every target, then secure all originals before changing
            // either the Skill or a configuration (including install all).
            let mut clients = Vec::new();
            for t in targets {
                let dir = if is_dsh {
                    dsh_dir.clone()
                } else {
                    home_dir.join(format!(".{t}"))
                };
                let patch = if no_mcp {
                    None
                } else if is_dsh {
                    Some(McpPatch::prepare_dsh(&dir, &mcp_entry)?)
                } else {
                    Some(prepare_mcp_json(dir.join("mcp.json"), &mcp_entry)?)
                };
                clients.push((t, dir, patch));
            }
            if !dry_run {
                for (_, _, patch) in &clients {
                    if let Some(patch) = patch {
                        patch.backup()?;
                    }
                }
                if !cfg_path.exists() {
                    cfg.save(Some(&cfg_path))?;
                }
            }

            let mut actions = Vec::new();
            for (t, dot_dir, patch) in clients {
                if !no_skill {
                    let skill_dir = dot_dir.join("skills").join("engram");
                    let refs_dir = skill_dir.join("references");
                    if !dry_run {
                        fs::create_dir_all(&refs_dir)?;
                        for (name, content) in engram::clients::FILES {
                            builder::atomic_write_durable(&skill_dir.join(name), content)?;
                        }
                    }
                    actions.push(serde_json::json!({
                        "target": t,
                        "kind": "skill",
                        "path": skill_dir,
                        "applied": !dry_run
                    }));
                }
                if let Some(patch) = patch {
                    if !dry_run {
                        patch.apply()?;
                    }
                    actions.push(serde_json::json!({
                        "target": t,
                        "kind": "mcp",
                        "path": patch.path,
                        "applied": !dry_run
                    }));
                }
            }

            let build_summary = if !dry_run && !no_build {
                Some(builder::run_build(
                    &cfg,
                    &kb_root,
                    &BuildOptions {
                        force: false,
                        quiet: json,
                        allow_prune: false,
                    },
                )?)
            } else {
                None
            };

            if json {
                writeln_stdout(&serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": dry_run,
                    "config_path": cfg_path,
                    "kb_root": kb_root,
                    "actions": actions,
                    "mcp_entry": mcp_entry,
                    "build": build_summary
                }))?)?;
            } else {
                if dry_run {
                    writeln_stdout("[dry-run] 预览安装计划（未写入任何文件）：")?;
                } else {
                    writeln_stdout("Engram 客户端集成已完成：")?;
                }
                for a in &actions {
                    writeln_stdout(&format!(
                        "- [{}] {} → {}",
                        a["target"].as_str().unwrap_or(""),
                        a["kind"].as_str().unwrap_or(""),
                        a["path"].as_str().unwrap_or("")
                    ))?;
                }
                if let Some(ref s) = build_summary {
                    writeln_stdout("")?;
                    print_build_summary(s)?;
                }
                if !dry_run {
                    let clients = if is_dsh {
                        "DeepSeek Harness"
                    } else {
                        "WorkBuddy / CodeBuddy"
                    };
                    writeln_stdout(&format!(
                        "\n提示：重启或刷新 {clients} 后加载已安装的组件。"
                    ))?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Probe { json } => {
            let discovery = cfg.discover_sources();
            let srcs = &adapters::probe_sources(discovery.sources);
            let mut rows = Vec::new();
            let mut coverage = adapters::Coverage::default();
            for src in srcs {
                let mut row = adapters::Coverage::default();
                for f in &src.files {
                    if let Err(e) = row.inspect(f, &src.agent) {
                        if !json {
                            let _ = writeln!(
                                io::stderr(),
                                "[warn] probe parse failed ({}): {e}",
                                f.display()
                            );
                        }
                    }
                }
                coverage.merge(row);
                rows.push(serde_json::json!({
                    "agent": src.agent,
                    "files": src.files.len(),
                    "sessions": row.sessions,
                    "coverage":row,
                    "root": src.root
                }));
            }
            let total_sessions = coverage.sessions;
            let parse_errors = coverage.failed;
            if !json {
                if let Some(warning) = discovery.unsupported_logs.warning() {
                    writeln_stdout(&warning)?;
                }
                for sk in &discovery.skipped_files {
                    let _ = writeln!(
                        io::stderr(),
                        "[warn] skipped oversized {} source {} ({} bytes > {} bytes limit)",
                        sk.agent,
                        sk.path.display(),
                        sk.size_bytes,
                        sk.limit_bytes
                    );
                }
            }
            if json {
                writeln_stdout(&serde_json::to_string_pretty(&serde_json::json!({
                    "total_sessions": total_sessions,
                    "coverage": coverage,
                    "unsupported_logs":discovery.unsupported_logs,
                    "parse_errors": parse_errors,
                    "sources": rows,
                    "skipped_files": discovery.skipped_files,
                    "explicit_roots_all_skipped": discovery.explicit_roots_all_skipped
                }))?)?;
            } else if srcs.is_empty() {
                if discovery.unsupported_logs.total > 0 {
                    writeln_stdout("未发现可解析的本地 AI 客户端转录。")?;
                } else if discovery.skipped_files.is_empty() {
                    writeln_stdout(
                        "未发现任何本地 AI 客户端转录。可在 config.json 中添加 sources。",
                    )?;
                } else {
                    writeln_stdout(&format!(
                        "未发现可解析的本地 AI 客户端转录（有 {} 个文件因超出大小上限被跳过）。",
                        discovery.skipped_files.len()
                    ))?;
                }
            } else {
                writeln_stdout(&format!(
                    "{:<12} {:>6} {:>8}  路径",
                    "客户端", "文件", "会话"
                ))?;
                for r in &rows {
                    writeln_stdout(&format!(
                        "{:<12} {:>6} {:>8}  {}",
                        r["agent"].as_str().unwrap_or(""),
                        r["files"].as_u64().unwrap_or(0),
                        r["sessions"].as_u64().unwrap_or(0),
                        r["root"].as_str().unwrap_or("")
                    ))?;
                }
                writeln_stdout(&format!(
                    "文件覆盖：有效 {}，空或无对话 {}，子代理 {}，失败 {}。",
                    coverage.parsed, coverage.empty, coverage.subagent, coverage.failed
                ))?;
                writeln_stdout(&format!(
                    "\n合计 {} 个会话，来自 {} 个来源（解析失败 {} 文件，超限跳过 {} 文件）。",
                    total_sessions,
                    srcs.len(),
                    parse_errors,
                    discovery.skipped_files.len()
                ))?;
            }
            if !discovery.explicit_roots_all_skipped.is_empty() {
                let _ = writeln!(
                    io::stderr(),
                    "[error] explicit source(s) contained only oversized/skipped files: {}",
                    discovery
                        .explicit_roots_all_skipped
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                return Ok(ExitCode::FAILURE);
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Build {
            force,
            quiet,
            allow_prune,
            json,
        } => {
            let summary = builder::run_build(
                &cfg,
                &kb_root,
                &BuildOptions {
                    force,
                    quiet: quiet || json,
                    allow_prune,
                },
            )?;
            if json {
                writeln_stdout(&serde_json::to_string_pretty(&summary)?)?;
            } else if !quiet {
                print_build_summary(&summary)?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Workspace { action, json } => {
            workspace_cli::run(&cfg, &kb_root, action, json)?;
            Ok(ExitCode::SUCCESS)
        }

        Commands::Search {
            query,
            role,
            since,
            agent,
            cwd,
            worktree_only,
            tag,
            limit,
            offset,
            max_tokens,
            no_synonyms,
            force_gate,
            json,
        } => {
            if worktree_only {
                cfg.restrict_to_worktree(cwd.as_deref().unwrap_or_default())?;
            }
            if role.is_some() && query.trim().is_empty() {
                bail!("--role requires a non-empty search query");
            }
            let preview = !json && !query.trim().is_empty() && limit.is_none();
            let limit = limit.unwrap_or(if preview { 1 } else { 6 });
            if limit == 0 {
                bail!("--limit must be >= 1");
            }
            if max_tokens == 0 {
                bail!("--max-tokens must be >= 1");
            }
            let gate = match cli_gate_guard(&cfg, &kb_root, force_gate, json, &["hits"])? {
                ControlFlow::Continue(lock) => lock,
                ControlFlow::Break(code) => return Ok(code),
            };
            let clamped_limit = limit.clamp(1, 100);
            let clamped_tokens = max_tokens.min(16_000);
            let opts = SearchOptions {
                query,
                role,
                since,
                agent,
                cwd,
                tag,
                limit: clamped_limit,
                offset,
                use_synonyms: !no_synonyms,
                force_gate,
            };
            if preview {
                write_stdout(&recall::search_preview(
                    &cfg,
                    &kb_root,
                    &opts,
                    clamped_tokens,
                )?)?;
                return Ok(ExitCode::SUCCESS);
            }
            let t0 = Instant::now();
            let (page, snapshot) = recall::search_page_with_snapshot(&cfg, &kb_root, &opts, &gate);
            let (page, snapshot) = (page?, snapshot?);
            let elapsed = t0.elapsed().as_millis();
            if json {
                writeln_stdout(&serde_json::to_string_pretty(&serde_json::json!({
                    "elapsed_ms": elapsed,
                    "checked_at": snapshot.checked_at,
                    "has_unindexed_changes": snapshot.has_unindexed_changes,
                    "primary_terms": page.primary,
                    "synonym_terms": page.synonyms,
                    "empty_hint": page.empty_hint,
                    "hits": page.into_public_hits()
                }))?)?;
            } else {
                let report = snapshot.notice() + &page.report(elapsed);
                write_stdout(&enforce_token_budget(&report, clamped_tokens))?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Feedback {
            outcome,
            calls,
            repeated,
            clear,
        } => {
            let report = if outcome.is_some() || clear {
                engram::feedback::record(&kb_root, outcome, calls.unwrap_or(1), repeated)?
            } else {
                engram::feedback::stats(&kb_root)?
            };
            print_receipt(&report)
        }
        Commands::Privacy { action } => action.run(&cfg, &kb_root),
        Commands::Memory(args) => args.run(&cfg, &kb_root),
        Commands::Savings {
            cwd,
            mut query,
            agent,
            since,
            limit,
            max_tokens,
        } => {
            let _lock =
                match cli_gate_result(recall::gate_for_snapshot(&kb_root, false)?, true, &[])? {
                    ControlFlow::Continue(lock) => lock,
                    ControlFlow::Break(code) => return Ok(code),
                };
            if query.is_empty() {
                query.push(String::new());
            }
            let opts = SearchOptions {
                cwd: Some(cwd),
                agent,
                since,
                limit,
                ..Default::default()
            };
            print_receipt(&efficiency::replay(
                &cfg,
                &kb_root,
                opts,
                query,
                max_tokens.min(12000),
            )?)
        }
        Commands::Recall {
            plan,
            measurement,
            query,
            rewrites,
            cwd,
            worktree_only,
            intent,
            role,
            max_tokens,
            force_gate,
            json,
        } => {
            if worktree_only {
                cfg.restrict_to_worktree(&cwd)?;
            }
            let measure = measurement.requested()?;
            let request = recall::Request::new_with_role(
                &cfg,
                &cwd,
                &query,
                intent,
                role,
                max_tokens.map(|n| n.min(12000)),
            )?
            .with_rewrites(rewrites)?;
            if plan {
                return print_receipt(&request.plan(intent != recall::Intent::Auto));
            }
            let _gate = match cli_gate_guard(&cfg, &kb_root, force_gate, json || measure, &[])? {
                ControlFlow::Continue(lock) => lock,
                ControlFlow::Break(code) => return Ok(code),
            };
            let resolved_cwd = request.cwd().to_owned();
            let mut answer = request.run(&cfg, &kb_root)?;
            if measure {
                let usage = efficiency::measure(
                    &cfg,
                    &kb_root,
                    &resolved_cwd,
                    &mut answer.text,
                    answer.sources.iter().map(String::as_str).collect(),
                    measurement.if_known.as_deref(),
                )?;
                return print_receipt(
                    &serde_json::json!({"intent":answer.intent,"text":answer.text,"usage":usage}),
                );
            }
            if json {
                return print_receipt(&answer);
            }
            write_stdout(&answer.text)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Context {
            measurement,
            brief,
            query,
            cwd,
            worktree_only,
            since,
            agent,
            limit,
            max_tokens,
            force_gate,
            json,
        } => {
            if worktree_only {
                cfg.restrict_to_worktree(&cwd)?;
            }
            let measure = measurement.requested()?;
            let key = if brief { "items" } else { "sessions" };
            let _gate = match cli_gate_guard(&cfg, &kb_root, force_gate, json || measure, &[key])? {
                ControlFlow::Continue(lock) => lock,
                ControlFlow::Break(code) => return Ok(code),
            };
            let budget = max_tokens.min(12_000);
            let opts = SearchOptions {
                query,
                cwd: Some(cwd),
                since,
                agent,
                limit,
                force_gate,
                ..SearchOptions::default()
            };
            if measure {
                let mut answer = efficiency::context_answer(&cfg, &kb_root, &opts, budget, brief)?;
                let usage = efficiency::measure(
                    &cfg,
                    &kb_root,
                    opts.cwd.as_deref().unwrap(),
                    &mut answer.text,
                    answer.sources.iter().map(String::as_str).collect(),
                    measurement.if_known.as_deref(),
                )?;
                return print_receipt(&serde_json::json!({"text":answer.text,"usage":usage}));
            }
            if brief {
                let report = recall::project_brief(&cfg, &kb_root, &opts, budget)?;
                if json {
                    return print_receipt(&report);
                }
                write_stdout(&report.render(budget))?;
                return Ok(ExitCode::SUCCESS);
            }
            let report = recall::project_context(&cfg, &kb_root, &opts, budget)?;
            if json {
                writeln_stdout(&serde_json::to_string_pretty(&report)?)?;
            } else {
                write_stdout(&report.render(budget))?;
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Decisions {
            query,
            evidence,
            before,
            deep,
            status,
            overview,
            by_day,
            kind,
            limit,
        } => evidence.run(
            &cfg,
            &kb_root,
            EvidenceView::Decisions {
                query,
                before,
                view: if status {
                    recall::DecisionView::Status
                } else if by_day {
                    recall::DecisionView::ByDay
                } else if overview {
                    recall::DecisionView::Overview
                } else {
                    recall::DecisionView::TimelineKinds(kind.into_iter().collect())
                },
            },
            deep,
            limit,
        ),

        Commands::Inbox {
            evidence,
            query,
            all_terms,
            any_term,
            state,
            view,
            since_last,
            catch_up,
            reason,
            summary,
            compact,
            item,
            show_ids,
            profile,
            actions,
            until,
            deep,
            limit,
        } => {
            let request = if actions.checkpoint || actions.undo_checkpoint {
                EvidenceView::Checkpoint {
                    undo: actions.undo_checkpoint,
                }
            } else if let Some((id, change)) = actions.change(until) {
                EvidenceView::UpdateInbox {
                    id,
                    change,
                    catch_up,
                }
            } else {
                let view = if since_last {
                    Some(recall::InboxView::Changes)
                } else {
                    view
                };
                EvidenceView::Inbox {
                    filter: recall::InboxFilter::new(view, state, reason, catch_up)?
                        .with_summary(summary)
                        .with_compact(compact)
                        .with_query(
                            query
                                .as_deref()
                                .map(|q| recall::InboxQuery::from_flags(q, all_terms, any_term))
                                .transpose()?,
                        )
                        .with_item(item, show_ids),
                    profile,
                }
            };
            evidence.run(&cfg, &kb_root, request, deep, limit)
        }

        Commands::Show {
            session_id,
            mode,
            query,
            at,
            max_tokens,
            unlimited,
            force_gate,
        } => {
            if session_id.trim().is_empty() {
                bail!("session ID must not be empty");
            }
            let mode = mode
                .as_deref()
                .unwrap_or(if at.is_some() { "timeline" } else { "summary" });
            if !matches!(mode, "summary" | "conclusions" | "full" | "timeline") {
                bail!("--mode must be one of summary, conclusions, full, timeline");
            }
            let at = if let Some(location) = at {
                if query.is_some() || mode != "timeline" {
                    bail!("--at requires timeline mode and cannot be combined with --query");
                }
                Some(
                    location
                        .parse::<recall::Reference>()
                        .map_err(|_| anyhow::anyhow!("invalid --at reference"))?,
                )
            } else {
                None
            };
            if !unlimited && max_tokens == 0 {
                bail!("--max-tokens must be >= 1 (or pass --unlimited explicitly)");
            }
            let _gate = match cli_gate_guard(&cfg, &kb_root, force_gate, false, &[])? {
                ControlFlow::Continue(lock) => lock,
                ControlFlow::Break(code) => return Ok(code),
            };
            let budget = if unlimited {
                usize::MAX / 4
            } else {
                max_tokens.min(12_000)
            };
            let body = match at {
                Some(at) => recall::show_at(&kb_root, &session_id, &at, budget),
                None => recall::show_session_configured(
                    &cfg,
                    &kb_root,
                    &session_id,
                    mode,
                    query.as_deref(),
                    budget,
                ),
            }?;
            match body {
                Some(body) => {
                    write_stdout(&body)?;
                    Ok(ExitCode::SUCCESS)
                }
                None => {
                    let _ = writeln!(io::stderr(), "[!] 未找到会话");
                    Ok(ExitCode::from(4))
                }
            }
        }

        Commands::Topics { archives, json } => {
            let _read_lock = KbReadLock::acquire(&kb_root)?;
            let db = Database::open_readonly(&kb_root)?;
            db.ensure_consistent_for_read(&kb_root)?;
            let topics = db.load_topics(archives)?;
            if json {
                writeln_stdout(&serde_json::to_string_pretty(&topics)?)?;
            } else {
                writeln_stdout(&format!(
                    "{:<24} {:>6} {:>8} {:>10} {:<8} 文件",
                    "主题", "会话", "页Tok", "覆盖Tok", "读法"
                ))?;
                for t in topics {
                    writeln_stdout(&format!(
                        "{:<24} {:>6} {:>8} {:>10} {:<8} {}",
                        t.title,
                        t.sessions.len(),
                        t.payload_tokens,
                        t.covered_tokens,
                        t.read_hint,
                        t.file_path
                    ))?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::ReadTopic {
            topic,
            filter,
            force_full,
            max_tokens,
            unlimited,
            force_gate,
        } => {
            if !unlimited && max_tokens == 0 {
                bail!("--max-tokens must be >= 1 (or pass --unlimited explicitly)");
            }
            let _gate = match cli_gate_guard(&cfg, &kb_root, force_gate, false, &[])? {
                ControlFlow::Continue(lock) => lock,
                ControlFlow::Break(code) => return Ok(code),
            };
            let budget = if unlimited {
                usize::MAX / 4
            } else {
                max_tokens.min(12_000)
            };
            match read_topic_page(&kb_root, &topic, filter.as_deref(), force_full, budget)? {
                Some((_, content)) => {
                    write_stdout(&content)?;
                    Ok(ExitCode::SUCCESS)
                }
                None => {
                    let _ = writeln!(io::stderr(), "[!] 未找到主题页：{topic}");
                    Ok(ExitCode::from(4))
                }
            }
        }

        Commands::Related {
            entity,
            limit,
            force_gate,
            json,
        } => {
            if limit == 0 {
                bail!("--limit must be >= 1");
            }
            let _gate = match cli_gate_guard(&cfg, &kb_root, force_gate, json, &["edges"])? {
                ControlFlow::Continue(lock) => lock,
                ControlFlow::Break(code) => return Ok(code),
            };
            let db = Database::open_readonly(&kb_root)?;
            db.ensure_consistent_for_read(&kb_root)?;
            let edges = db.related_entities(&entity, limit.clamp(1, 100))?;
            if json {
                writeln_stdout(&serde_json::to_string_pretty(&edges)?)?;
            } else if edges.is_empty() {
                writeln_stdout(&format!("未找到与 `{entity}` 共现的关联实体。"))?;
            } else {
                writeln_stdout(&format!("与 `{entity}` 共现最多的实体/主题："))?;
                for e in edges {
                    writeln_stdout(&format!(
                        "- {} ↔ {} （共现 {} 次，会话：{}）",
                        e.source,
                        e.target,
                        e.weight,
                        e.sessions
                            .iter()
                            .take(3)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Report { json } => {
            let _read_lock = KbReadLock::acquire(&kb_root)?;
            let db = Database::open_readonly(&kb_root)?;
            db.ensure_consistent_for_read(&kb_root)?;
            let gate = load_gate(&kb_root);
            let discovery = cfg.discover_sources();
            let health = db.health(&discovery.skipped_files)?;
            let pending = builder::has_changes_in_sources(&cfg, &kb_root, &discovery.sources)?;
            let topics = db.load_topics(false)?;
            let archives = db.load_topics(true)?;
            let sessions = db.load_all_sessions()?;
            let mut by_agent: BTreeMap<String, usize> = BTreeMap::new();
            for s in &sessions {
                *by_agent.entry(s.agent.clone()).or_insert(0) += 1;
            }
            let hint_page = topics.iter().filter(|t| t.read_hint == "page").count();
            let hint_either = topics.iter().filter(|t| t.read_hint == "either").count();
            let hint_grep = topics.iter().filter(|t| t.read_hint == "grep").count();
            if json {
                writeln_stdout(&serde_json::to_string_pretty(&serde_json::json!({
                    "generated_at": builder::now_str(),
                    "gate": gate,
                    "sessions": sessions.len(),
                    "health": health,
                    "unsupported_logs":discovery.unsupported_logs,
                    "has_unindexed_changes": pending,
                    "by_agent": by_agent,
                    "topic_pages": topics.len(),
                    "archive_pages": archives.len().saturating_sub(topics.len()),
                    "read_hints": {
                        "page": hint_page,
                        "either": hint_either,
                        "grep": hint_grep
                    }
                }))?)?;
            } else {
                let mut agents_vec: Vec<(&String, &usize)> = by_agent.iter().collect();
                agents_vec.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
                let agents_str: Vec<String> = agents_vec
                    .into_iter()
                    .map(|(k, v)| format!("{k}×{v}"))
                    .collect();
                writeln_stdout(&format!("Engram 审核报告 {}", builder::now_str()))?;
                if let Some(warning) = discovery.unsupported_logs.warning() {
                    writeln_stdout(&warning)?;
                }
                if let Some(g) = gate {
                    writeln_stdout(&format!("自检：{} ｜ {}", g.status, g.reason))?;
                    writeln_stdout(&format!(
                        "压缩比：{:.1}:1（有效 {:.1}:1）｜ 回本比：{:.2}（2×{} ÷ ({}+{})）",
                        g.compression,
                        g.effective_compression,
                        g.payoff,
                        g.median_session_tokens,
                        g.median_page_tokens,
                        g.overhead_tokens
                    ))?;
                }
                if pending {
                    writeln_stdout("检测到未索引变化，可运行 engram build 更新。")?;
                }
                for (agent, h) in &health {
                    writeln_stdout(&format!(
                        "{agent}  仅提问 {} · 原始目录缺失 {} · 未归属 {} · 手动归属 {}（含通用对话 {}） · 未知顺序 {} · 截断 {} · 未识别消息 {} · 排除 {} · 空来源 {} · 超限文件 {}",
                        h.prompt_only, h.missing_cwd, h.unassigned, h.workspace_overrides, h.general, h.timeline_unknown, h.truncated_messages,
                        h.unsupported_messages, h.excluded_sessions, h.empty_files, h.oversized_files
                    ))?;
                }
                writeln_stdout(&format!(
                    "总会话：{}（{}）｜ 主题页：{} ｜ 归档页：{}",
                    sessions.len(),
                    agents_str.join("、"),
                    topics.len(),
                    archives.len().saturating_sub(topics.len())
                ))?;
                writeln_stdout(&format!(
                    "读法分布：page={hint_page} ｜ either={hint_either} ｜ grep={hint_grep}"
                ))?;
                if !topics.is_empty() {
                    let sample: Vec<&str> =
                        topics.iter().take(3).map(|t| t.title.as_str()).collect();
                    writeln_stdout(&format!("抽查建议：{}", sample.join("、")))?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Lint { json } => {
            let report = builder::run_lint(&kb_root)?;
            if json {
                writeln_stdout(&serde_json::to_string_pretty(&report)?)?;
            } else {
                writeln_stdout(&format!(
                    "校验 {} 个文件 + {} 条 DB 记录：凭据 {} 处，结构错误 {} 处，I/O 错误 {} 处。",
                    report.files_checked,
                    report.db_rows_checked,
                    report.leak_count,
                    report.structural_errors,
                    report.io_errors
                ))?;
                for issue in &report.issues {
                    writeln_stdout(&format!(
                        "[{}] {}: {}",
                        issue.severity, issue.file, issue.message
                    ))?;
                }
            }
            // Dedicated non-overlapping exit codes: 5 = credential leaks, 6 = structural/IO errors
            if report.leak_count > 0 {
                Ok(ExitCode::from(5))
            } else if report.structural_errors > 0 || report.io_errors > 0 {
                Ok(ExitCode::from(6))
            } else {
                Ok(ExitCode::SUCCESS)
            }
        }

        Commands::Stats { json } => {
            let _read_lock = KbReadLock::acquire(&kb_root)?;
            let db = Database::open_readonly(&kb_root)?;
            db.ensure_consistent_for_read(&kb_root)?;
            let sessions = db.load_all_sessions()?;
            let topics = db.load_topics(true)?;
            let gate = load_gate(&kb_root);
            let db_bytes = fs::metadata(&db.path).map(|m| m.len()).unwrap_or(0);
            let mut by_agent: BTreeMap<String, usize> = BTreeMap::new();
            for s in &sessions {
                *by_agent.entry(s.agent.clone()).or_insert(0) += 1;
            }
            let payload = serde_json::json!({
                "kb_root": kb_root,
                "db_bytes": db_bytes,
                "sessions": sessions.len(),
                "by_agent": by_agent,
                "pages": topics.len(),
                "gate": gate
            });
            if json {
                writeln_stdout(&serde_json::to_string_pretty(&payload)?)?;
            } else {
                writeln_stdout(&format!("知识库目录：{}", kb_root.display()))?;
                writeln_stdout(&format!(
                    "SQLite FTS5 数据库：{:.1} KB",
                    db_bytes as f64 / 1024.0
                ))?;
                writeln_stdout(&format!(
                    "会话数：{} ｜ 页面数：{}",
                    sessions.len(),
                    topics.len()
                ))?;
                if let Some(g) = gate {
                    writeln_stdout(&format!(
                        "门禁：{} ｜ 压缩比 {:.1}:1（有效 {:.1}:1）｜ 回本比 {:.2}",
                        g.status, g.compression, g.effective_compression, g.payoff
                    ))?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Mcp => {
            mcp::serve_stdio(&cfg, &kb_root)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn print_receipt(report: &impl serde::Serialize) -> Result<ExitCode> {
    writeln_stdout(&serde_json::to_string_pretty(report)?)?;
    Ok(ExitCode::SUCCESS)
}

struct McpPatch {
    path: PathBuf,
    original: Option<String>,
    updated: String,
}

fn read_mcp_config(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(meta) if !meta.is_file() => bail!("refusing to replace non-regular {}", path.display()),
        Ok(_) => Ok(Some(fs::read_to_string(path)?)),
    }
}

impl McpPatch {
    fn backup(&self) -> Result<()> {
        let Some(original) = &self.original else {
            return Ok(());
        };
        if original == &self.updated {
            return Ok(());
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        for n in 0u64.. {
            let mut name = self.path.as_os_str().to_owned();
            name.push(".bak");
            if n != 0 {
                name.push(format!(".{n}"));
            }
            let mut file = match options.open(&name) {
                Ok(file) => file,
                Err(e)
                    if e.kind() == io::ErrorKind::AlreadyExists
                        && fs::symlink_metadata(&name)?.is_file() =>
                {
                    continue
                }
                Err(e) => return Err(e).context("cannot create MCP configuration backup"),
            };
            let result = file
                .write_all(original.as_bytes())
                .and_then(|_| file.sync_all());
            drop(file);
            if let Err(e) = result {
                let _ = fs::remove_file(&name);
                return Err(e).context("cannot save MCP configuration backup");
            }
            return Ok(());
        }
        bail!("no available MCP configuration backup name")
    }

    fn apply(&self) -> Result<()> {
        if self.original != read_mcp_config(&self.path)? {
            bail!(
                "{} changed during installation; please retry",
                self.path.display()
            );
        }
        if self.original.as_ref() != Some(&self.updated) {
            builder::atomic_write_durable(&self.path, &self.updated)?;
        }
        Ok(())
    }
}

/// Merge the server without replacing unrelated MCP servers or top-level fields.
fn prepare_mcp_json(mcp_path: PathBuf, entry: &serde_json::Value) -> Result<McpPatch> {
    let original = read_mcp_config(&mcp_path)?;
    let trimmed = original.as_deref().unwrap_or_default().trim();
    let mut root: serde_json::Value = if trimmed.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(trimmed).map_err(|e| {
            anyhow::anyhow!(
                "existing {} contains invalid JSON (refusing to overwrite): line {}, col {}",
                mcp_path.display(),
                e.line(),
                e.column()
            )
        })?
    };
    let Some(obj) = root.as_object_mut() else {
        bail!("existing {} root must be a JSON object", mcp_path.display());
    };
    if !obj.contains_key("mcpServers") {
        obj.insert("mcpServers".to_string(), serde_json::json!({}));
    }
    let Some(servers) = obj.get_mut("mcpServers").and_then(|v| v.as_object_mut()) else {
        bail!(
            "existing {} `mcpServers` field must be a JSON object",
            mcp_path.display()
        );
    };
    let updated = if servers.get("engram") == Some(entry) {
        original.clone().unwrap_or_default()
    } else {
        servers.insert("engram".to_owned(), entry.clone());
        serde_json::to_string_pretty(&root)?
    };
    Ok(McpPatch {
        path: mcp_path,
        original,
        updated,
    })
}

fn print_build_summary(s: &engram::model::BuildSummary) -> Result<()> {
    writeln_stdout(&format!(
        "构建完成（{} ms）｜ 扫描 {} 文件（解析 {}，增量跳过 {}，失败 {}）",
        s.elapsed_ms, s.files_total, s.files_parsed, s.files_skipped_cached, s.files_failed
    ))?;
    if s.files_appended > 0 {
        writeln_stdout(&format!(
            "追加解析 {} 个日志文件，已校验并跳过重复解码 {} 字节",
            s.files_appended, s.jsonl_bytes_reused
        ))?;
    }
    if s.secret_scan_bytes_reused > 0 || s.source_record_changes > 0 {
        writeln_stdout(&format!(
            "脱敏扫描跳过已校验的 {} 字节 ｜ 来源记录变更 {} 次",
            s.secret_scan_bytes_reused, s.source_record_changes
        ))?;
    }
    writeln_stdout(&format!(
        "会话 {}（写入 {}，删除 {}）｜ 主题页 {} ｜ 月档 {} ｜ 图谱边 {} ｜ 拦截凭据 {}",
        s.sessions_total,
        s.sessions_upserted,
        s.sessions_deleted,
        s.topic_pages,
        s.archive_pages,
        s.graph_edges,
        s.secrets_masked
    ))?;
    writeln_stdout(&format!(
        "门禁：{} ｜ 压缩比 {:.1}:1（有效 {:.1}:1）｜ 回本比 {:.2}（{}）",
        s.gate.status,
        s.gate.compression,
        s.gate.effective_compression,
        s.gate.payoff,
        s.gate.reason
    ))?;
    for w in &s.warnings {
        let _ = writeln!(io::stderr(), "[warn] {w}");
    }
    Ok(())
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_benchmark(n_sessions: usize) -> Result<ExitCode> {
    use std::time::Duration;

    const MIDDLE_NEEDLE: &str = "ENGRAM_BENCH_MIDDLE_ANCHOR_V120";

    if n_sessions == 0 {
        bail!("--sessions must be >= 1");
    }
    let base = std::env::temp_dir().join(format!("engram-bench-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let _cleanup = TempDirGuard(base.clone());
    let src_dir = base.join("transcripts");
    let kb_dir = base.join("kb");
    fs::create_dir_all(&src_dir)?;
    fs::create_dir_all(&kb_dir)?;

    // Each query has a known relevant workspace, independent of the search ranking.
    let topics = [
        (
            "rust",
            "sqlite",
            "fts5",
            "鉴权登录态优化与 SQLite FTS5 BM25 索引调优",
            "登录态",
        ),
        (
            "docker",
            "nginx",
            "redis",
            "Docker Compose 部署 Nginx 反向代理与 Redis 缓存",
            "docker redis",
        ),
        (
            "react",
            "typescript",
            "vite",
            "React TypeScript 前端构建 Vite 打包性能优化",
            "react typescript",
        ),
        (
            "postgres",
            "oauth",
            "jwt",
            "PostgreSQL 连接池排查与 OAuth JWT 认证改造",
            "postgres oauth",
        ),
        (
            "kubernetes",
            "grafana",
            "prometheus",
            "Kubernetes Pod OOM 排查与 Prometheus 告警配置",
            "grafana prometheus",
        ),
    ];

    let generation_started = Instant::now();
    let anchor = format!("定位标记 {MIDDLE_NEEDLE} 已写入校验段。");
    let long_session = n_sessions / 2;
    for i in 0..n_sessions {
        let (t1, t2, t3, title, _) = topics[i % topics.len()];
        let sid = format!("bench-sess-{i:04}");
        let ts = 1_760_000_000i64 + (i as i64) * 3600;
        let line1 = serde_json::json!({
            "type": "session_meta",
            "timestamp": ts,
            "payload": { "session_id": sid, "cwd": format!("/workspace/{t1}-service") }
        });
        let line2 = serde_json::json!({
            "type": "response_item",
            "timestamp": ts + 10,
            "payload": {
                "type": "message",
                "role": "user",
                "content": format!("请帮我排查 {title}，特别是 {t1} 和 {t2} 的 UserAuthMiddleware 延迟问题，以及 {t3} 配置。")
            }
        });
        let mut padding = format!(
            "详细排查过程：检查了 src/{t1}/handler.rs 与 /etc/{t2}/config.toml，测试版本 v2.4.{i}。\n"
        )
        .repeat(18);
        if i == long_session {
            // 13,000 chars on each side escape both 12k windows and fit the 32,768-char cap.
            let flank = "中段上下文用于校验。".repeat(1300);
            padding.push_str(&flank);
            padding.push_str(&anchor);
            padding.push_str(&flank);
            padding.push('\n');
        }
        let line3 = serde_json::json!({
            "type": "response_item",
            "timestamp": ts + 30,
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": format!(
                    "{padding}根因定位：是 {t1} 连接未启用 WAL 且 UserAuthMiddleware 重复查询 {t2}。\n\
                     最终决定：改用 {t3} 缓存并开启批处理，实测延迟从 420ms 降到 14ms。\n\
                     踩坑注意：不要在热路径同步刷新索引。\n\
                     cargo test --release\n\
                     API_KEY=sk-bench1234567890abcdef"
                )
            }
        });
        let body = format!("{line1}\n{line2}\n{line3}\n");
        fs::write(src_dir.join(format!("rollout-{sid}.jsonl")), body)?;
    }
    let generation_time = generation_started.elapsed();

    let cfg = Config {
        kb_root: kb_dir.to_string_lossy().to_string(),
        sources: vec![SourceConfig {
            agent: "codex".to_string(),
            root: src_dir.to_string_lossy().to_string(),
        }],
        sources_only: true,
        ..Config::default()
    };

    // Include setup and teardown outside the builder's internal clock.
    let cold_started = Instant::now();
    let cold = builder::run_build(
        &cfg,
        &kb_dir,
        &BuildOptions {
            force: true,
            quiet: true,
            allow_prune: true,
        },
    )?;
    let cold_time = cold_started.elapsed();

    let warm_started = Instant::now();
    let warm = builder::run_build(
        &cfg,
        &kb_dir,
        &BuildOptions {
            force: false,
            quiet: true,
            allow_prune: false,
        },
    )?;
    let warm_time = warm_started.elapsed();

    let queries = &topics[..n_sessions.min(topics.len())];
    let search = |query: &str, offset, limit| {
        recall::run_search(
            &cfg,
            &kb_dir,
            &SearchOptions {
                query: query.to_string(),
                offset,
                limit,
                force_gate: true,
                ..SearchOptions::default()
            },
        )
        .map(|(hits, _, _)| hits)
    };
    // Preserve the original batch average. Time each search separately so
    // the new totals exclude workspace checks and later quality probes.
    let mut hit_time = Duration::ZERO;
    let q0 = Instant::now();
    let mut total_hits = 0usize;
    let mut failures = Vec::new();
    for &(topic, _, _, _, query) in queries {
        let start = Instant::now();
        let hits = search(query, 0, 5)?;
        hit_time += start.elapsed();
        let expected_cwd = format!("/workspace/{topic}-service");
        if !hits.iter().any(|hit| hit.cwd == expected_cwd) {
            failures.push(format!("Top-5 未找到 {query} 的预期工作区 {expected_cwd}"));
        }
        total_hits += hits.len();
    }
    let avg_q_us = q0.elapsed().as_micros() / (queries.len() as u128);
    let top5_hits = queries.len() - failures.len();

    // Query strings deliberately absent from the synthetic dataset. Include
    // scoring and the full substring fallback, outside the Top-5 timing.
    let mut miss_times = [0.0; 2];
    let mut miss_time = Duration::ZERO;
    let mut miss_count = 0;
    for (i, q) in [
        "zqmppwcvylruxnsf",
        "zqmppwcvylruxnsf pvqkbujfyxbkam tkmahfxnvgxyz dvvweopxqmnk rrowaplcojcxy itrrmtvoiuwq",
    ]
    .iter()
    .enumerate()
    {
        let mut samples = [0u128; 3];
        for sample in &mut samples {
            let start = Instant::now();
            let hits = search(q, 0, 6)?;
            let elapsed = start.elapsed();
            *sample = elapsed.as_micros();
            miss_time += elapsed;
            miss_count += 1;
            if !hits.is_empty() {
                failures.push("无命中检索返回了无关会话".to_string());
                break;
            }
        }
        samples.sort_unstable();
        miss_times[i] = samples[1] as f64 / 1000.0;
    }

    // Check context absent from the query so an echoed heading cannot pass the test.
    let target = format!("codex:bench-sess-{long_session:04}");
    let long_hits = search(MIDDLE_NEEDLE, 0, 3)?;
    let long_body_ok = long_hits.first().is_some_and(|h| {
        h.tier == 3 // A substring fallback would not exercise the FTS index.
            && h.canonical_id == target
            && h.snippet.contains(&anchor)
            && h.match_location.is_some()
    });
    let full_recovery_ok =
        show_session_with_query(&kb_dir, &target, "full", Some(MIDDLE_NEEDLE), 800)?
            .is_some_and(|txt| txt.contains(&anchor));
    let p1 = search("UserAuthMiddleware", 0, 10)?;
    let p2 = search("UserAuthMiddleware", 10, 10)?;
    let combined = search("UserAuthMiddleware", 0, 20)?;
    let p_ids: Vec<&str> = p1
        .iter()
        .chain(p2.iter())
        .map(|h| h.canonical_id.as_str())
        .collect();
    let c_ids: Vec<&str> = combined.iter().map(|h| h.canonical_id.as_str()).collect();
    let pagination_consistent = p1.len() == n_sessions.min(10)
        && c_ids.len() == n_sessions.min(20)
        && p_ids == c_ids
        && p_ids.iter().collect::<std::collections::HashSet<_>>().len() == p_ids.len();

    let lint = builder::run_lint(&kb_dir)?;

    writeln_stdout(&format!("=== Engram Benchmark ({n_sessions} sessions) ==="))?;
    writeln_stdout(&format!(
        "冷启动全量构建：{} ms（{} 原始 tok → {} 页 tok，压缩比 {:.1}:1，有效 {:.1}:1）",
        cold.elapsed_ms,
        cold.gate.raw_tokens,
        cold.gate.page_tokens,
        cold.gate.compression,
        cold.gate.effective_compression
    ))?;
    writeln_stdout(&format!(
        "增量零变更刷新：{} ms（跳过缓存文件 {}/{}）",
        warm.elapsed_ms, warm.files_skipped_cached, warm.files_total
    ))?;
    writeln_stdout(&format!(
        "FTS5 BM25 + 同义词召回平均延迟：{:.2} ms（{} 组查询共命中 {} 条）",
        avg_q_us as f64 / 1000.0,
        queries.len(),
        total_hits
    ))?;
    writeln_stdout(&format!(
        "无命中检索中位数 ｜ 单词 {:.2} ms ｜ 六词 {:.2} ms",
        miss_times[0], miss_times[1]
    ))?;
    writeln_stdout(&format!(
        "检索质量评测：Top-5 命中率 {}/{} ｜ 长正文分块定位={} ｜ full原文恢复={} ｜ 分页一致={}",
        top5_hits,
        queries.len(),
        long_body_ok,
        full_recovery_ok,
        pagination_consistent
    ))?;
    writeln_stdout(&format!(
        "多标签主题页：{} ｜ 实体图谱边：{} ｜ 拦截密钥：{} ｜ Lint 泄漏：{}（校验 {} 文件 + {} DB 行）",
        cold.topic_pages,
        cold.graph_edges,
        cold.secrets_masked,
        lint.leak_count,
        lint.files_checked,
        lint.db_rows_checked
    ))?;
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    writeln_stdout(&format!("测试数据生成 {:.3} ms", ms(generation_time)))?;
    writeln_stdout(&format!(
        "全量建库耗时 {:.3} ms ｜ 零变更刷新耗时 {:.3} ms",
        ms(cold_time),
        ms(warm_time)
    ))?;
    writeln_stdout(&format!(
        "命中检索合计 {:.3} ms（{} 次） ｜ 未命中检索合计 {:.3} ms（{} 次）",
        ms(hit_time),
        queries.len(),
        ms(miss_time),
        miss_count
    ))?;

    for issue in &lint.issues {
        writeln_stdout(&format!(
            "  [{}] {}: {}",
            issue.severity, issue.file, issue.message
        ))?;
    }

    if lint.leak_count > 0 {
        return Ok(ExitCode::from(5));
    }
    if lint.structural_errors > 0 || lint.io_errors > 0 {
        return Ok(ExitCode::from(6));
    }
    if !long_body_ok {
        let first = long_hits.first().map_or("未命中", |h| &h.canonical_id);
        failures.push(format!("长正文分块定位，预期 {target}，首位为 {first}"));
    }
    if !full_recovery_ok {
        failures.push("full 原文恢复".to_string());
    }
    if !pagination_consistent {
        failures.push("分页一致性与去重".to_string());
    }
    if !failures.is_empty() {
        bail!("检索质量评测未通过：{}", failures.join("、"));
    }
    bench_quality::run(&base)?;
    Ok(ExitCode::SUCCESS)
}

impl EvidenceArgs {
    fn run(
        self,
        cfg: &Config,
        root: &Path,
        view: EvidenceView,
        deep: bool,
        limit: Option<u8>,
    ) -> Result<ExitCode> {
        let mut restricted;
        let cfg = if self.worktree_only {
            restricted = cfg.clone();
            restricted.restrict_to_worktree(&self.cwd)?;
            &restricted
        } else {
            cfg
        };
        let (defaults, empty_lists, before): (_, &[&str], _) = match &view {
            EvidenceView::Decisions { query, before, .. } => {
                if query.trim().is_empty() {
                    bail!("query must not be empty");
                }
                (
                    recall::decision_defaults(deep),
                    &["events"],
                    before.as_deref(),
                )
            }
            EvidenceView::Inbox { .. }
            | EvidenceView::UpdateInbox { .. }
            | EvidenceView::Checkpoint { .. } => {
                (recall::inbox_defaults(deep), &["events", "items"], None)
            }
        };
        if self.cwd.trim().is_empty() {
            bail!("--cwd must not be empty");
        }
        let (default_limit, default_budget) = defaults;
        let budget = self.max_tokens.unwrap_or(default_budget).min(12_000);
        if budget == 0 {
            bail!("--max-tokens must be >= 1");
        }
        let range = recall::DecisionRange::parse(self.since.as_deref(), before)?;
        let gate = match cli_gate_guard(cfg, root, self.force_gate, self.json, empty_lists)? {
            ControlFlow::Continue(lock) => lock,
            ControlFlow::Break(code) => return Ok(code),
        };
        let mut opts = SearchOptions {
            cwd: Some(self.cwd),
            since: self.since,
            agent: self.agent,
            limit: limit.map_or(default_limit, usize::from),
            force_gate: self.force_gate,
            ..SearchOptions::default()
        };
        let cursor = self.cursor.as_ref();
        let report = match view {
            EvidenceView::Decisions { query, view, .. } => {
                opts.query = query;
                view.page_in(cfg, root, &opts, budget, cursor, range)?
            }
            EvidenceView::Inbox { filter, profile } => {
                let result = recall::filtered_inbox_page(cfg, root, &opts, budget, filter, cursor)?;
                if profile {
                    let mut out = serde_json::to_value(&result)?;
                    out["timings_us"] = serde_json::to_value(&result.timings_us)?;
                    writeln_stdout(&serde_json::to_string_pretty(&out)?)?;
                    return Ok(ExitCode::SUCCESS);
                }
                result
            }
            EvidenceView::Checkpoint { undo } => {
                drop(gate);
                let result = recall::update_checkpoint(cfg, root, &opts, undo)?;
                if self.json {
                    writeln_stdout(&serde_json::to_string_pretty(&result)?)?;
                } else {
                    write_stdout(&result.render())?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            EvidenceView::UpdateInbox {
                id,
                change,
                catch_up,
            } => {
                // The writer rechecks the gate under its own exclusive lock.
                drop(gate);
                let undo = matches!(change, recall::InboxChange::Undo);
                let result =
                    recall::update_inbox_in_scope(cfg, root, &opts, &id, change, catch_up)?;
                if self.json {
                    writeln_stdout(&serde_json::to_string_pretty(&result)?)?;
                } else {
                    let mut receipt = result.render();
                    if undo {
                        receipt.insert_str(0, "已撤销上次操作 · ");
                    }
                    write_stdout(&receipt)?;
                }
                return Ok(ExitCode::SUCCESS);
            }
        };
        if self.json {
            writeln_stdout(&serde_json::to_string_pretty(&report)?)?;
        } else {
            write_stdout(&report.render(budget))?;
        }
        Ok(ExitCode::SUCCESS)
    }
}

fn cli_gate_guard(
    cfg: &Config,
    kb_root: &Path,
    force_gate: bool,
    json: bool,
    empty_lists: &[&str],
) -> Result<ControlFlow<ExitCode, KbReadLock>> {
    cli_gate_result(
        gate_for_read(cfg, kb_root, force_gate, &mut 0)?,
        json,
        empty_lists,
    )
}

fn cli_gate_result(
    (check, lock): (GateCheck, KbReadLock),
    json: bool,
    empty_lists: &[&str],
) -> Result<ControlFlow<ExitCode, KbReadLock>> {
    let (status, reason, code) = match check {
        GateCheck::Allowed => return Ok(ControlFlow::Continue(lock)),
        GateCheck::Dormant(reason) => ("dormant", reason, 3),
        GateCheck::Uninitialized(reason) => ("uninitialized", reason, 6),
        GateCheck::Corrupt(reason) => ("corrupt", reason, 6),
    };
    if json {
        let mut message = serde_json::json!({ "status": status, "reason": reason });
        for &key in empty_lists {
            message[key] = serde_json::json!([]);
        }
        writeln_stdout(&serde_json::to_string_pretty(&message)?)?;
    } else if status == "dormant" {
        let _ = writeln!(io::stderr(), "[休眠] {reason}");
        let _ = writeln!(io::stderr(), "如确需本次强制查询，可加 --force-gate。");
    } else {
        let _ = writeln!(io::stderr(), "[{status}] {reason}");
    }
    Ok(ControlFlow::Break(ExitCode::from(code)))
}
