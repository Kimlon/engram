use crate::model::{Artifact, Conclusion};
use crate::tokenizer::is_cjk;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

static XML_STRIP_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").unwrap(),
        Regex::new(r"(?s)<task-notification>.*?</task-notification>").unwrap(),
        Regex::new(r"(?s)<ADDITIONAL_METADATA>.*?</ADDITIONAL_METADATA>").unwrap(),
        Regex::new(r"(?s)<USER_SETTINGS_CHANGE>.*?</USER_SETTINGS_CHANGE>").unwrap(),
        Regex::new(r"(?s)<SYSTEM_MESSAGE>.*?</SYSTEM_MESSAGE>").unwrap(),
        Regex::new(r"(?s)<environment_context>.*?</environment_context>").unwrap(),
        Regex::new(r"(?s)<app-context>.*?</app-context>").unwrap(),
        Regex::new(r"(?s)<user_info>.*?</user_info>").unwrap(),
        Regex::new(r"(?s)<identity_context>.*?</identity_context>").unwrap(),
        Regex::new(r"(?s)<project_context>.*?</project_context>").unwrap(),
        Regex::new(r"(?s)<permissions[^>]*>.*?</permissions>").unwrap(),
        Regex::new(r"(?s)<collaboration_mode>.*?</collaboration_mode>").unwrap(),
    ]
});

static USER_REQ_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<USER_REQUEST>\s*(.*?)\s*</USER_REQUEST>").unwrap());

static MULTI_NL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());

// Strips Markdown list/quote/heading prefixes (`- `, `* `, `> `, `1. `, `2) `) WITHOUT eating `2024年...`!
static LIST_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:[-*•·>#]+\s+|\d{1,2}[.)、]\s+)").unwrap());

static OFFER_CN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:要不要我|要不要先|需要我|是否需要|需不需要|我可以(?:帮你|为你|继续|先)|你希望(?:我)?|请问|请确认|请告诉我|告诉我(?:你|您的)|你可以选择|如果你(?:需要|想要|希望)|如需|下一步(?:我)?(?:可以|要不要))",
    )
    .unwrap()
});

static OFFER_EN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:would you like|do you want me to|shall i|should i|let me know if|feel free to|if you(?:'d| would) like|want me to|can i help)",
    )
    .unwrap()
});

// Negation patterns that prevent unresolved/rejected statements from being promoted as conclusions.
static NEG_FIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:尚未解决|还没解决|未解决|没有解决|无法解决|未能解决|尚未修复|还没修复|未修复|没有修复|未能修复|并非根因|not\s+(?:yet\s+)?(?:fixed|resolved|solved)|didn't\s+fix|doesn't\s+fix|failed\s+to\s+(?:fix|resolve)|still\s+(?:broken|failing))",
    )
    .unwrap()
});

static NEG_DECISION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:不能采用|不建议采用|未采用|暂不采用|放弃采用|不要采用|暂未决定|还没决定|cannot\s+adopt|should\s+not\s+adopt|not\s+decided)",
    )
    .unwrap()
});

static NEG_PITFALL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:regression\s+tests?\s+(?:pass|passed|green|ok)|no\s+regression|zero\s+regression|没有报错|无报错|没有冲突)")
        .unwrap()
});

const PITFALL_CN: &[&str] = &[
    "踩坑",
    "不能用",
    "不要用",
    "不要直接",
    "报错",
    "坑点",
    "误判",
    "误伤",
    "失效",
    "冲突",
    "注意不要",
    "注意避免",
    "禁止",
    "切忌",
];
const PITFALL_EN: &[&str] = &[
    "pitfall",
    "caveat",
    "gotcha",
    "avoid ",
    "must not",
    "do not use",
    "never use",
    "fails when",
    "broken when",
    "warning:",
    "watch out",
    "regression bug",
    "regression introduced",
    "caused a regression",
    "deadlock",
];

const FIX_CN: &[&str] = &[
    "根因",
    "已修复",
    "修复了",
    "解决了",
    "已解决",
    "纠正",
    "定位到",
    "原因是",
];
const FIX_EN: &[&str] = &[
    "root cause",
    "fixed by",
    "resolved by",
    "workaround",
    "the fix is",
    "solved by",
    "caused by",
    "bug was",
];

const DECISION_CN: &[&str] = &[
    "结论",
    "最终",
    "定稿",
    "决定",
    "改为",
    "改用",
    "推翻",
    "作废",
    "统一使用",
    "统一改用",
    "采用",
    "选型",
    "因此决定",
    "所以改用",
    "所以采用",
    "必须先",
];
const DECISION_EN: &[&str] = &[
    "decision:",
    "decided to",
    "switched to",
    "migrated to",
    "conclusion:",
    "tl;dr",
    "takeaway",
    "we chose",
    "opted for",
    "finalized",
    "settled on",
    "therefore we",
];

const FINDING_CN: &[&str] = &["实测", "验证通过", "已生效", "发现原因", "结果是"];
const FINDING_EN: &[&str] = &[
    "benchmark",
    "measured",
    "verified that",
    "turns out",
    "confirmed that",
    "in practice",
];

// Quoted paths (captures macOS `Application Support` and Windows `Program Files` intact!)
static QUOTED_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"["'`]((?:[A-Za-z]:\\|~?/(?:Users|home|etc|opt|var|usr|tmp|srv|app|workspace|Library))[^"'`\n]{3,220})["'`]"#)
        .unwrap()
});

static PATH_WIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[A-Za-z]:\\[^\s"'<>|，。；）】`]+"#).unwrap());

// ASCII path segments only (prevents CJK gluing like `/etc/hosts文件`), allows `=` prefix (`--prefix=/opt/x`), up to 24 segments.
static PATH_NIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(^|[\s(`"'=])((?:~|\.\.?|/(?:Users|home|etc|opt|var|usr|tmp|srv|app|workspace))(?:/[A-Za-z0-9_.\-@+]+){1,24})"#)
        .unwrap()
});

static REL_CODE_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\b((?:src|tests|scripts|references|packages|apps|crates|cmd|internal|pkg|lib)/[A-Za-z0-9_.\-/]+\.(?:rs|py|ts|tsx|js|jsx|go|java|kt|cpp|c|h|md|toml|json|yaml|yml|sql|sh))\b"#)
        .unwrap()
});

// Tightened command extractor: explicit `$ ` allows any known binary; bare lines require unambiguous
// CLI binaries OR subcommands for English words (`go build/test/run/mod`, `make build/test/...`, `python -m/-c/*.py`)
// so prose sentences ("go to the settings page", "make sure", "python is great") are NEVER captured!
static CMD_PROMPT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^\s*\$\s+((?:cargo|rustc|python3?|uv|pip3?|npm|npx|pnpm|yarn|bun|git|docker|kubectl|helm|curl|ssh|sqlite3|psql|make|cmake|go|brew|systemctl|chmod|engram)\s+[^\n]{2,160})$",
    )
    .unwrap()
});

static CMD_BARE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^\s*((?:(?:cargo|rustc|uv|pip3?|npm|npx|pnpm|yarn|bun|git|docker|kubectl|helm|curl|ssh|sqlite3|psql|cmake|brew|systemctl|chmod|engram)\s+[^\n]{2,150})|(?:go\s+(?:build|test|run|mod|get|install|vet|fmt|work)\b[^\n]{0,140})|(?:make\s+(?:all|build|test|clean|install|check|run|release|lint|fmt|docker|[a-z0-9_\-]+=[A-Za-z0-9_./\-]+)\b[^\n]{0,120})|(?:python3?\s+(?:-[mc]\s+\S+|\S+\.py)\b[^\n]{0,140}))$",
    )
    .unwrap()
});

static VER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b([A-Za-z][A-Za-z0-9_\-]{1,18}\s+v?\d+\.\d+(?:\.\d+)?|v\d+\.\d+\.\d+)\b").unwrap()
});

static VER_NOISE_PREFIXES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "at", "in", "on", "of", "to", "by", "for", "from", "with", "about", "around", "over",
        "under", "after", "before", "waited", "took", "spent", "cost", "used", "step", "line",
        "section", "page", "item", "part", "chapter", "table", "figure", "ratio", "score",
    ]
    .into_iter()
    .collect()
});

static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://[^\s"'<>)\]}，。；]+"#).unwrap());

static ERR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(ECONNREFUSED|ECONNRESET|ETIMEDOUT|EACCES|ENOENT|EADDRINUSE|EPIPE|EPERM|EHOSTUNREACH|SQLITE_[A-Z_]{2,}|ERR_[A-Z0-9_]{2,}|E0\d{3}\b|HTTP\s+[45]\d\d|(?:TypeError|ValueError|RuntimeError|KeyError|NullPointerException|panicked at)[^\n]{0,80})")
        .unwrap()
});

pub fn clean_text(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let mut s = if let Some(cap) = USER_REQ_RE.captures(raw) {
        cap.get(1).map(|m| m.as_str()).unwrap_or(raw).to_string()
    } else {
        raw.to_string()
    };

    for re in XML_STRIP_RES.iter() {
        s = re.replace_all(&s, "\n").into_owned();
    }

    let filtered: Vec<&str> = s
        .lines()
        .filter(|line| {
            let t = line.trim();
            !t.starts_with("The current local time is:")
                && !t.starts_with("<truncated ")
                && !t.starts_with("Command exited with code")
        })
        .collect();
    let joined = filtered.join("\n");
    MULTI_NL_RE.replace_all(joined.trim(), "\n\n").into_owned()
}

pub fn is_boilerplate(text: &str) -> bool {
    let head = text.trim_start();
    if head.is_empty() {
        return true;
    }
    let prefixes = [
        "<app-context>",
        "<user_info>",
        "<identity_context>",
        "<project_context>",
        "<environment_context>",
        "<codex_apps_client_time_context>",
        "<permissions",
        "<collaboration_mode>",
        "# AGENTS.md instructions",
        "<SYSTEM_MESSAGE>",
    ];
    prefixes.iter().any(|p| head.starts_with(p))
}

#[derive(Default)]
struct TokenEstimate {
    cjk: usize,
    other: usize,
}

impl TokenEstimate {
    fn add(&mut self, ch: char) {
        if is_cjk(ch) {
            self.cjk += 1;
        } else {
            self.other += 1;
        }
    }

    fn tokens(&self) -> usize {
        ((self.cjk as f64 / 1.15) + (self.other as f64 / 3.2)).ceil() as usize
    }
}

pub fn est_tokens(text: &str) -> usize {
    let mut estimate = TokenEstimate::default();
    for ch in text.chars() {
        estimate.add(ch);
    }
    estimate.tokens()
}

/// Long lines after a heading can still fill the remaining budget.
pub(crate) fn budget_prefix(text: &str, max_tokens: usize) -> &str {
    let mut estimate = TokenEstimate::default();
    for (offset, ch) in text.char_indices() {
        estimate.add(ch);
        if estimate.tokens() > max_tokens {
            return &text[..offset];
        }
    }
    text
}

/// Split text into sentences while PRESERVING sentence-ending punctuation (`？`, `?`, `。`, `！`)
/// so question filtering works reliably for both Chinese and English!
fn split_sentences_preserving_punct(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    for i in 0..len {
        let c = chars[i];
        if c == '\n' {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            cur.clear();
            continue;
        }
        cur.push(c);
        let end_cn = matches!(c, '。' | '！' | '？' | '；');
        let end_en = matches!(c, '?' | '!')
            || (c == '.' && chars.get(i + 1).map(|n| n.is_whitespace()).unwrap_or(true));
        if end_cn || end_en {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            cur.clear();
        }
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
    out
}

pub fn extract_conclusions(asst: &[String], cap: usize) -> Vec<Conclusion> {
    if cap == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let start = asst.len().saturating_sub(6);

    for msg in asst[start..].iter().rev() {
        let prose = strip_code_fences(msg);
        for seg in split_sentences_preserving_punct(&prose) {
            let stripped = LIST_PREFIX_RE.replace(seg.trim(), "");
            let s = stripped.trim();
            // Reject questions BEFORE stripping punctuation!
            if s.ends_with('?') || s.ends_with('？') {
                continue;
            }
            let char_len = s.chars().count();
            if !(14..=360).contains(&char_len) {
                continue;
            }
            if OFFER_CN_RE.is_match(s) || OFFER_EN_RE.is_match(s) {
                continue;
            }
            let Some(kind) = classify_conclusion(s) else {
                continue;
            };
            let dedup_key: String = s.chars().take(48).collect::<String>().to_lowercase();
            if seen.insert(dedup_key) {
                let text = if char_len > 280 {
                    let head: String = s.chars().take(280).collect();
                    format!("{head}...")
                } else {
                    s.to_string()
                };
                out.push(Conclusion {
                    kind: kind.to_string(),
                    text,
                });
                if out.len() >= cap {
                    return out;
                }
            }
        }
    }
    out
}

fn classify_conclusion(s: &str) -> Option<&'static str> {
    let low = s.to_lowercase();
    if !NEG_PITFALL_RE.is_match(s)
        && (PITFALL_CN.iter().any(|m| s.contains(m)) || PITFALL_EN.iter().any(|m| low.contains(m)))
    {
        return Some("pitfall");
    }
    if !NEG_FIX_RE.is_match(s)
        && (FIX_CN.iter().any(|m| s.contains(m)) || FIX_EN.iter().any(|m| low.contains(m)))
    {
        return Some("fix");
    }
    if !NEG_DECISION_RE.is_match(s)
        && (DECISION_CN.iter().any(|m| s.contains(m))
            || DECISION_EN.iter().any(|m| low.contains(m)))
    {
        return Some("decision");
    }
    if !NEG_FIX_RE.is_match(s)
        && (FINDING_CN.iter().any(|m| s.contains(m)) || FINDING_EN.iter().any(|m| low.contains(m)))
    {
        return Some("finding");
    }
    None
}

/// Strip matched ```` ``` ```` and `~~~` code fences and 4-space indented code blocks.
/// Unclosed fences do NOT discard the rest of the message!
fn strip_code_fences(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut skip = vec![false; lines.len()];
    let mut open_idx: Option<(usize, char)> = None;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let fence_char = if trimmed.starts_with("```") {
            Some('`')
        } else if trimmed.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        if let Some(fc) = fence_char {
            if let Some((start_i, open_fc)) = open_idx {
                if open_fc == fc {
                    for slot in &mut skip[start_i..=i] {
                        *slot = true;
                    }
                    open_idx = None;
                }
            } else {
                open_idx = Some((i, fc));
            }
        }
    }
    // If a fence was unclosed, only skip the opening marker line itself (never drop the tail prose!)
    if let Some((start_i, _)) = open_idx {
        skip[start_i] = true;
    }

    let mut out = String::with_capacity(text.len());
    for (i, line) in lines.iter().enumerate() {
        if skip[i] || line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub fn extract_artifacts(prompts: &[String], asst: &[String], cap: usize) -> Vec<Artifact> {
    if cap == 0 {
        return Vec::new();
    }
    let a_start = asst.len().saturating_sub(6);
    let mut blob = String::new();
    for a in &asst[a_start..] {
        blob.push_str(a);
        blob.push('\n');
    }
    // Symmetric prompt coverage: first 3 + last 6 prompts (deduped by index)
    let mut p_indices: Vec<usize> = (0..prompts.len().min(3)).collect();
    let p_tail_start = prompts.len().saturating_sub(6);
    for i in p_tail_start..prompts.len() {
        if !p_indices.contains(&i) {
            p_indices.push(i);
        }
    }
    for i in p_indices {
        blob.push_str(&prompts[i]);
        blob.push('\n');
    }

    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut per_kind: HashMap<String, usize> = HashMap::new();

    let mut push = |kind: &str,
                    val: &str,
                    skip_if_quoted_prefix: bool,
                    max_for_kind: usize,
                    max_len: usize| {
        let v = if kind == "cmd" {
            // Preserve trailing `.` in CLI commands like `go test ./...` or `docker build .`!
            val.trim()
                .trim_end_matches(|c: char| ",;）)`'\"".contains(c))
        } else {
            val.trim()
                .trim_end_matches(|c: char| ".,;:）)`'\"".contains(c))
        };
        // Only skip unquoted path prefix if an already-captured quoted path has `v` + space (e.g. `Application Support`)
        if skip_if_quoted_prefix
            && seen
                .iter()
                .any(|s| s.starts_with(v) && s.as_bytes().get(v.len()).copied() == Some(b' '))
        {
            return;
        }
        let kind_cnt = *per_kind.get(kind).unwrap_or(&0);
        if kind_cnt < max_for_kind
            && v.len() >= 4
            && v.len() <= max_len
            && out.len() < cap
            && seen.insert(v.to_string())
        {
            *per_kind.entry(kind.to_string()).or_insert(0) += 1;
            out.push(Artifact {
                kind: kind.to_string(),
                value: v.to_string(),
            });
        }
    };

    // Per-kind quotas prevent one noisy category from starving paths/errors/URLs!
    let cmd_cap = (cap / 3).max(4);
    let path_cap = (cap / 2).max(5);
    let err_cap = (cap / 4).max(3);
    let ver_cap = 2;
    let url_cap = 3;

    for m in CMD_PROMPT_RE.captures_iter(&blob) {
        if let Some(c) = m.get(1) {
            push("cmd", c.as_str(), false, cmd_cap, 180);
        }
    }
    for m in CMD_BARE_RE.captures_iter(&blob) {
        if let Some(c) = m.get(1) {
            push("cmd", c.as_str(), false, cmd_cap, 180);
        }
    }
    for m in QUOTED_PATH_RE.captures_iter(&blob) {
        if let Some(p) = m.get(1) {
            push("path", p.as_str(), false, path_cap, 240);
        }
    }
    for m in PATH_NIX_RE.captures_iter(&blob) {
        if let Some(p) = m.get(2) {
            push("path", p.as_str(), true, path_cap, 240);
        }
    }
    for m in REL_CODE_PATH_RE.captures_iter(&blob) {
        if let Some(p) = m.get(1) {
            push("path", p.as_str(), false, path_cap, 240);
        }
    }
    for m in PATH_WIN_RE.find_iter(&blob) {
        let cand = m.as_str();
        if cand.len() > 8 {
            push("path", cand, true, path_cap, 240);
        }
    }
    for m in ERR_RE.find_iter(&blob) {
        push("error", m.as_str(), false, err_cap, 180);
    }
    for m in VER_RE.find_iter(&blob) {
        let cand = m.as_str();
        let first_word = cand
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !VER_NOISE_PREFIXES.contains(first_word.as_str()) {
            push("version", cand, false, ver_cap, 64);
        }
    }
    for m in URL_RE.find_iter(&blob) {
        if !m.as_str().contains("shields.io") {
            push("url", m.as_str(), false, url_cap, 260);
        }
    }

    out
}
