use crate::model::{Artifact, Conclusion, Phase, Role, Turn};
use crate::tokenizer::is_cjk;
use aho_corasick::AhoCorasick;
use regex::Regex;
use std::borrow::Cow;
use std::collections::HashSet;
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

// Strips Markdown list/quote/heading prefixes (`- `, `* `, `> `, `1. `, `2) `) WITHOUT eating `2024年...`!
static LIST_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:[-*•·>#]+\s+|\d{1,2}[.)、]\s+)").unwrap());

pub(crate) static OFFER_CN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:要不要我|要不要先|需要我|是否需要|需不需要|我可以(?:帮你|为你|继续|先)|你希望(?:我)?|请问|请确认|请告诉我|告诉我(?:你|您的)|你可以选择|如果你(?:需要|想要|希望)|如需|下一步(?:我)?(?:可以|要不要))",
    )
    .unwrap()
});

pub(crate) static OFFER_EN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:would you like|do you want me to|shall i|should i|let me know if|feel free to|if you(?:'d| would) like|want me to|can i help)",
    )
    .unwrap()
});

// Negation patterns that prevent unresolved/rejected statements from being promoted as conclusions.
pub(crate) static NEG_FIX_RE: LazyLock<Regex> = LazyLock::new(|| {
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
pub(crate) static QUOTED_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"["'`]((?:[A-Za-z]:\\|~?/(?:Users|home|etc|opt|var|usr|tmp|srv|app|workspace|Library))[^"'`\n]{3,220})["'`]"#)
        .unwrap()
});

pub(crate) static PATH_WIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[A-Za-z]:\\[^\s"'<>|，。；）】`]+"#).unwrap());

// ASCII path segments only (prevents CJK gluing like `/etc/hosts文件`), allows `=` prefix (`--prefix=/opt/x`), up to 24 segments.
pub(crate) static PATH_NIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(^|[\s(`"'=])((?:~|\.\.?|/(?:Users|home|etc|opt|var|usr|tmp|srv|app|workspace))(?:/[A-Za-z0-9_.\-@+]+){1,24})"#)
        .unwrap()
});

pub(crate) static REL_CODE_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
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
        r"(?m)\A((?:(?:cargo|rustc|uv|pip3?|npm|npx|pnpm|yarn|bun|git|docker|kubectl|helm|curl|ssh|sqlite3|psql|cmake|brew|systemctl|chmod|engram)\s+[^\n]{2,150})|(?:go\s+(?:build|test|run|mod|get|install|vet|fmt|work)\b[^\n]{0,140})|(?:make\s+(?:all|build|test|clean|install|check|run|release|lint|fmt|docker|[a-z0-9_\-]+=[A-Za-z0-9_./\-]+)\b[^\n]{0,120})|(?:python3?\s+(?:-[mc]\s+\S+|\S+\.py)\b[^\n]{0,140}))$",
    )
    .unwrap()
});

pub(crate) static COMMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:commit(?:ted)?|提交(?:号|哈希)?|revision|sha)\s*(?:[:：#]|为|是)?\s*[`*]*([a-f0-9]{7,40})\b").unwrap()
});

const VERSION: &str = r"[A-Za-z][A-Za-z0-9_\-]{1,18}\s+v?\d+\.\d+(?:\.\d+)?|v\d+\.\d+\.\d+";
pub(crate) static VER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\b({VERSION})\b")).unwrap());

// Versions always start and finish with word characters. Explicit neighbors
// keep the regex engine on its fast path even in a long non-ASCII transcript.
pub(crate) static VER_WITH_CONTEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?:^|\W)({VERSION})(?:$|\W)")).unwrap());

pub(crate) static VER_NOISE_PREFIXES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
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
    let mut s = Cow::Borrowed(raw);
    if raw.contains('<') {
        if let Some(m) = USER_REQ_RE.captures(raw).and_then(|cap| cap.get(1)) {
            s = Cow::Borrowed(m.as_str());
        }
        for re in XML_STRIP_RES.iter() {
            if let Cow::Owned(cleaned) = re.replace_all(&s, "\n") {
                s = Cow::Owned(cleaned);
            }
        }
    }
    let keep = |line: &str| {
        let t = line.trim();
        !t.starts_with("The current local time is:")
            && !t.starts_with("<truncated ")
            && !t.starts_with("Command exited with code")
    };
    if !s.contains('\n') {
        return if keep(&s) {
            s.trim().to_owned()
        } else {
            String::new()
        };
    }
    // Defer a blank line until more text arrives. This keeps at most
    // two consecutive newlines and drops leading or trailing whitespace.
    let mut joined = String::with_capacity(s.len());
    let mut blank = false;
    for line in s.lines() {
        if !keep(line) {
            continue;
        }
        if line.is_empty() {
            blank = true;
            continue;
        }
        if joined.is_empty() {
            joined.push_str(line.trim_start());
        } else {
            if blank {
                joined.push('\n');
            }
            joined.push('\n');
            joined.push_str(line);
        }
        blank = false;
    }
    joined.truncate(joined.trim_end().len());
    joined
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
        if !ch.is_ascii() && is_cjk(ch) {
            self.cjk += 1;
        } else {
            self.other += 1;
        }
    }

    fn add_text(&mut self, text: &str) {
        if text.is_ascii() {
            self.other += text.len();
        } else {
            let mut cjk = 0;
            let mut total = 0;
            for ch in text.chars() {
                cjk += usize::from(!ch.is_ascii() && is_cjk(ch));
                total += 1;
            }
            self.cjk += cjk;
            self.other += total - cjk;
        }
    }

    fn tokens(&self) -> usize {
        ((self.cjk as f64 / 1.15) + (self.other as f64 / 3.2)).ceil() as usize
    }
}

pub fn est_tokens(text: &str) -> usize {
    let mut estimate = TokenEstimate::default();
    estimate.add_text(text);
    estimate.tokens()
}

// Match prompts.join("\n") + "\n" + asst.join("\n"), including the
// middle separator when one or both sides are empty. Round only once.
pub(crate) fn message_stats(prompts: &[String], asst: &[String]) -> (usize, usize) {
    let mut estimate = TokenEstimate {
        cjk: 0,
        other: prompts.len().saturating_sub(1) + 1 + asst.len().saturating_sub(1),
    };
    for msg in prompts.iter().chain(asst) {
        estimate.add_text(msg);
    }
    (estimate.other + estimate.cjk, estimate.tokens())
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

/// Borrow sentences with their original byte offsets. Keep terminal punctuation
/// so question filtering works for both Chinese and English.
pub(crate) fn sentence_spans(text: &str) -> Vec<(usize, &str)> {
    sentences(text, false).collect()
}

pub(crate) fn sentences(text: &str, collapse: bool) -> impl Iterator<Item = (usize, &str)> {
    let mut rest = text;
    let mut start = 0;
    std::iter::from_fn(move || {
        while !rest.is_empty() {
            let mut end = rest.len();
            for (i, ch) in rest.char_indices() {
                let next = i + ch.len_utf8();
                if matches!(ch, '\n' | '。' | '！' | '？' | '；' | '?' | '!')
                    || (ch == '.' && rest[next..].starts_with(char::is_whitespace))
                {
                    end = next;
                    break;
                }
            }
            let raw = &rest[..end];
            rest = &rest[end..];
            start += end;
            let sentence = raw.trim_start();
            let offset = start - sentence.len();
            let sentence = sentence.trim_end();
            if !sentence.is_empty() {
                // Only skip exact repeats with unconditional terminators.
                // A period can depend on the first character of the next sentence.
                if collapse && raw.ends_with(['。', '！', '？', '；', '?', '!']) {
                    while let Some(tail) = rest.strip_prefix(raw) {
                        rest = tail;
                        start += end;
                    }
                }
                return Some((offset, sentence));
            }
        }
        None
    })
}

const CHANGE_CN: &str = r"更正|纠正一下|改一下|改成|改为|改用|换成|重新决定|撤回|作废|推翻|取消之前|之前.{0,12}不对|不再使用|以后不要|别再|默认关闭|默认开启|按这个来|以这[个次]为准";
const CHANGE_EN: &str =
    r"actually|correction|instead|revert|scratch that|change (?:it |this )?to|no longer";

pub(crate) static USER_CHANGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i){CHANGE_CN}|\b(?:{CHANGE_EN})\b")).unwrap());

// Callers that need exact offsets retain USER_CHANGE. For a boolean test,
// the English alternatives have word characters at both ends, so explicit
// neighbors express the same boundaries on mixed Unicode text.
pub(crate) static HAS_CHANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i){CHANGE_CN}|(?:^|\W)(?:{CHANGE_EN})(?:$|\W)")).unwrap()
});

pub(crate) static PENDING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)尚未|仍需|还需|未(?:做|完成|测试|验收|验证|运行|解决|修复|通过)|待(?:确认|核实|验证|测试|处理|回归|联调)|下一步|\b(?:todo|pending|unverified|not (?:yet )?(?:tested|verified|run|done)|still need|remaining work|next steps?)\b").unwrap()
});
pub(crate) static DONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)已(?:经)?(?:完成|实现|更新|修复|通过|合并|提交|发布|部署|推送)|(?:测试|回归|编译|构建)通过|\b(?:completed|tests? passed|deployed|merged|implemented|verified)\b").unwrap()
});

pub fn extract_conclusions(asst: &[String], cap: usize) -> Vec<Conclusion> {
    extract_turn_conclusions(&[], asst, &[], cap)
}

/// Preserve the strongest evidence from the user even if many progress
/// messages followed it. With no ordering data, make no cross-role claims.
pub(crate) fn extract_turn_conclusions(
    prompts: &[String],
    asst: &[String],
    timeline: &[Turn],
    cap: usize,
) -> Vec<Conclusion> {
    if cap == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut last_change = None;
    for (pos, &turn) in timeline
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, t)| t.role == Role::Prompt)
    {
        let Some(msg) = prompts.get(turn.index) else {
            continue;
        };
        if !HAS_CHANGE.is_match(msg) {
            continue;
        }
        for (_, text) in sentence_spans(&strip_code_fences(msg)).into_iter().rev() {
            if text.starts_with('>')
                || text.ends_with(['?', '？'])
                || text.chars().count() > 360
                || !HAS_CHANGE.is_match(text)
                || !seen.insert(text.to_lowercase())
            {
                continue;
            }
            last_change.get_or_insert(pos);
            out.push(Conclusion {
                kind: "user_update".to_string(),
                text: text.to_owned(),
                origin: Some(turn),
            });
            break;
        }
        if out.len() >= cap.min(3) {
            break;
        }
    }
    let mut turns = vec![None; asst.len()];
    for (pos, turn) in timeline.iter().enumerate() {
        if turn.role == Role::Assistant && turn.index < turns.len() {
            turns[turn.index] = Some((pos, *turn));
        }
    }
    for (i, msg) in asst.iter().enumerate().rev() {
        if out.len() >= cap {
            break;
        }
        let origin = turns[i].map(|(_, t)| t);
        if origin.is_some_and(|t| t.phase == Phase::Commentary) {
            continue;
        }
        let stripped = strip_code_fences(msg);
        // Each line starts a new sentence. A repeated line from this turn
        // has the same origin, so accepted evidence is already in seen.
        // Length selects a cache slot. Always compare the entire line.
        let mut recent = [""; 16];
        let distinct = stripped.split('\n').filter(|&line| {
            let slot = line.len() % recent.len();
            std::mem::replace(&mut recent[slot], line) != line
        });
        let mut previous = None;
        for (_, seg) in distinct.flat_map(|line| sentences(line, true)) {
            // Repeated adjacent sentences from one turn have the same origin
            // and the existing case-insensitive deduplication keeps the first.
            if previous.replace(seg) == Some(seg) {
                continue;
            }
            // The segment already starts at a non-whitespace character.
            let text = if seg.as_bytes()[0].is_ascii_alphabetic() {
                seg
            } else {
                LIST_PREFIX_RE
                    .find(seg)
                    .map_or(seg, |m| seg[m.end()..].trim())
            };
            if text.ends_with(['?', '？']) || !(5..=360).contains(&text.chars().count()) {
                continue;
            }
            let lower = text.to_lowercase();
            let kind = if origin.is_some() && PENDING.is_match(text) {
                "pending"
            } else if let Some(kind) = classify_lowered(text, &lower) {
                if kind == "decision"
                    && turns[i]
                        .zip(last_change)
                        .is_some_and(|((pos, _), change)| pos < change)
                {
                    "earlier_decision"
                } else {
                    kind
                }
            } else if origin.is_some() && DONE.is_match(text) && !NEG_FIX_RE.is_match(text) {
                "reported_done"
            } else {
                continue;
            };
            if !OFFER_CN_RE.is_match(text) && !OFFER_EN_RE.is_match(text) && seen.insert(lower) {
                out.push(Conclusion {
                    kind: kind.to_owned(),
                    text: crate::db::clip_str(text, 280),
                    origin,
                });
                if out.len() >= cap {
                    return out;
                }
            }
        }
    }
    out
}

// Literal cues can overlap. Match in one pass, then apply the original
// category priority and negation rules independently of occurrence order.
static CUES: LazyLock<(AhoCorasick, Vec<usize>)> = LazyLock::new(|| {
    let mut patterns = Vec::new();
    let mut categories = Vec::new();
    for (i, (cn, en)) in [
        (PITFALL_CN, PITFALL_EN),
        (FIX_CN, FIX_EN),
        (DECISION_CN, DECISION_EN),
        (FINDING_CN, FINDING_EN),
    ]
    .into_iter()
    .enumerate()
    {
        patterns.extend(cn.iter().chain(en).copied());
        categories.resize(patterns.len(), i);
    }
    (AhoCorasick::new(patterns).unwrap(), categories)
});

pub(crate) fn classify_conclusion(s: &str) -> Option<&'static str> {
    classify_lowered(s, &s.to_lowercase())
}

fn classify_lowered(s: &str, lower: &str) -> Option<&'static str> {
    let (cues, categories) = &*CUES;
    let mut matches = [false; 4];
    for m in cues.find_overlapping_iter(lower) {
        matches[categories[m.pattern().as_usize()]] = true;
    }
    let [pitfall, fix, decision, finding] = matches;
    if pitfall && !NEG_PITFALL_RE.is_match(s) {
        return Some("pitfall");
    }
    if fix && !NEG_FIX_RE.is_match(s) {
        return Some("fix");
    }
    if decision && !NEG_DECISION_RE.is_match(s) {
        return Some("decision");
    }
    if finding && !NEG_FIX_RE.is_match(s) {
        return Some("finding");
    }
    None
}

/// Strip matched ```` ``` ```` and `~~~` code fences and 4-space indented code blocks.
/// Unclosed fences do NOT discard the rest of the message!
fn strip_code_fences(text: &str) -> Cow<'_, str> {
    // A missing final line break never changes the trimmed sentence spans.
    if !text.lines().any(|line| {
        let trimmed = line.trim_start();
        line.starts_with("    ")
            || line.starts_with('\t')
            || trimmed.starts_with("```")
            || trimmed.starts_with("~~~")
    }) {
        return Cow::Borrowed(text);
    }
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
    Cow::Owned(out)
}

pub fn extract_artifacts(prompts: &[String], asst: &[String], cap: usize) -> Vec<Artifact> {
    if cap == 0 {
        return Vec::new();
    }
    let assistant = &asst[asst.len().saturating_sub(6)..];
    // First three + last six prompts, without overlap.
    let head = prompts.len().min(3);
    let tail = prompts.len().saturating_sub(6).max(head);
    let messages = assistant
        .iter()
        .chain(&prompts[..head])
        .chain(&prompts[tail..]);
    let mut blob = String::with_capacity(messages.clone().map(|s| s.len() + 1).sum());
    for msg in messages {
        blob.push_str(msg);
        blob.push('\n');
    }
    artifacts_in(&blob, cap)
}

// Paths are line-local. A version can cross a newline only after a
// name ending in [A-Za-z0-9_-], possibly followed by whitespace. Keep
// those rows together so that a split never changes a match boundary.
fn artifact_sections(blob: &str, cap: usize) -> Vec<&str> {
    let mut sections = Vec::new();
    let mut begin = 0;
    let mut end = 0;
    for line in blob.split_inclusive('\n') {
        end += line.len();
        // After a name, a version can continue with whitespace, v, or
        // a decimal digit. Let the regex handle any non-ASCII byte.
        if blob
            .as_bytes()
            .get(end)
            .is_some_and(|&b| b <= b' ' || b == b'v' || b.is_ascii_digit() || !b.is_ascii())
            && line
                .trim_end()
                .as_bytes()
                .last()
                .is_none_or(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'-'))
        {
            continue;
        }
        let section = &blob[begin..end];
        begin = end;
        // Exact repetitions cannot add a distinct path or version.
        if sections.last() != Some(&section)
            && memchr::memchr2(b'/', b'.', section.as_bytes()).is_some()
        {
            sections.push(section);
            // Bound scratch space without discarding any remaining input.
            if sections.len() == cap && end < blob.len() {
                sections.push(&blob[end..]);
                break;
            }
        }
    }
    sections
}

fn artifacts_in<'a>(blob: &'a str, cap: usize) -> Vec<Artifact> {
    let mut out = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    // Return whether this group has room for more distinct values.
    let mut push = |kind: &str,
                    val: &'a str,
                    skip_if_quoted_prefix: bool,
                    remaining: &mut usize,
                    max_len: usize| {
        if *remaining == 0 || out.len() >= cap {
            return false;
        }
        let v = if kind == "cmd" {
            // Preserve trailing `.` in CLI commands like `go test ./...` or `docker build .`!
            val.trim()
                .trim_end_matches(|c: char| ",;）)`'\"".contains(c))
        } else {
            val.trim()
                .trim_end_matches(|c: char| ".,;:）)`'\"".contains(c))
        };
        // A quoted path containing a space already covers an unquoted prefix.
        if skip_if_quoted_prefix
            && seen
                .iter()
                .any(|s| s.starts_with(v) && s.as_bytes().get(v.len()) == Some(&b' '))
        {
            return true;
        }
        if (4..=max_len).contains(&v.len()) && seen.insert(v) {
            *remaining -= 1;
            out.push(Artifact {
                kind: kind.to_owned(),
                value: v.to_owned(),
            });
        }
        *remaining > 0 && out.len() < cap
    };

    // Per-kind quotas prevent one noisy category from starving paths/errors/URLs.
    let mut commits = 3;
    let mut commands = (cap / 3).max(4);
    let mut paths = (cap / 2).max(5);
    let mut errors = (cap / 4).max(3);
    let mut versions = 2;
    let mut urls = 3;

    for m in COMMIT_RE.captures_iter(blob) {
        let hash = m.get(1).unwrap().as_str();
        if !push("commit", hash, false, &mut commits, 40) {
            break;
        }
    }
    if blob.contains('$') {
        for m in CMD_PROMPT_RE.captures_iter(blob) {
            if !push("cmd", m.get(1).unwrap().as_str(), false, &mut commands, 180) {
                break;
            }
        }
    }

    // Bare commands must start a line after optional whitespace. Keep the
    // whole suffix available because a command's whitespace can span lines.
    let mut rest = blob;
    while commands > 0 {
        rest = rest.trim_start();
        if rest.as_bytes().first().is_some_and(u8::is_ascii_lowercase) {
            if let Some(m) = CMD_BARE_RE.find(rest) {
                if !push("cmd", m.as_str(), false, &mut commands, 180) {
                    break;
                }
                rest = &rest[m.end()..];
                continue;
            }
        }
        let Some((_, next)) = rest.split_once('\n') else {
            break;
        };
        rest = next;
    }

    let slash = blob.contains('/');
    let sections = if slash || blob.contains('.') {
        artifact_sections(blob, cap)
    } else {
        Vec::new()
    };
    let windows = memchr::memmem::find(blob.as_bytes(), b":\\").is_some();
    if (slash || windows) && memchr::memchr3(b'\'', b'"', b'`', blob.as_bytes()).is_some() {
        for m in QUOTED_PATH_RE.captures_iter(blob) {
            if !push("path", m.get(1).unwrap().as_str(), false, &mut paths, 240) {
                break;
            }
        }
    }
    if slash && paths > 0 {
        for m in sections
            .iter()
            .filter(|s| s.contains('/'))
            .flat_map(|s| PATH_NIX_RE.captures_iter(s))
        {
            if !push("path", m.get(2).unwrap().as_str(), true, &mut paths, 240) {
                break;
            }
        }
        for m in sections
            .iter()
            .filter(|s| s.contains('/'))
            .flat_map(|s| REL_CODE_PATH_RE.find_iter(s))
        {
            if !push("path", m.as_str(), false, &mut paths, 240) {
                break;
            }
        }
    }
    if windows && paths > 0 {
        for m in PATH_WIN_RE.find_iter(blob) {
            if m.len() > 8 && !push("path", m.as_str(), true, &mut paths, 240) {
                break;
            }
        }
    }

    for m in ERR_RE.find_iter(blob) {
        if !push("error", m.as_str(), false, &mut errors, 180) {
            break;
        }
    }

    'versions: for &section in &sections {
        // Keep non-ASCII successors for the regex's exact Unicode digit test.
        if !memchr::memchr_iter(b'.', section.as_bytes()).any(|i| {
            section
                .as_bytes()
                .get(i + 1)
                .is_some_and(|b| b.is_ascii_digit() || !b.is_ascii())
        }) {
            continue;
        }
        let mut start = 0;
        while let Some(caps) = VER_WITH_CONTEXT.captures_at(section, start) {
            let m = caps.get(1).unwrap();
            // Adjacent versions may share a single separator.
            start = m.end();
            let cand = m.as_str();
            let first = cand
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if !VER_NOISE_PREFIXES.contains(first.as_str())
                && !push("version", cand, false, &mut versions, 64)
            {
                break 'versions;
            }
        }
    }

    if slash && memchr::memmem::find(blob.as_bytes(), b"://").is_some() {
        for m in URL_RE.find_iter(blob) {
            if !m.as_str().contains("shields.io") && !push("url", m.as_str(), false, &mut urls, 260)
            {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_ranges_and_shared_version_separators() {
        let text = "cargo\n  test --locked\n$ cargo test --release\n  go test ./...\n\
                    中文v1.2.3 at 7.8 Rust １.２.３,Go v4.5.6,Python 3.12"
            .to_owned();
        let artifacts = extract_artifacts(&[], &[text], 12);
        let values: Vec<_> = artifacts
            .iter()
            .map(|a| (a.kind.as_str(), a.value.as_str()))
            .collect();
        assert_eq!(
            values,
            [
                ("cmd", "cargo test --release"),
                ("cmd", "cargo\n  test --locked"),
                ("cmd", "go test ./..."),
                ("version", "Rust １.２.３"),
                ("version", "Go v4.5.6"),
            ]
        );
    }

    #[test]
    fn duplicate_paths_consume_one_slot_and_preserve_other_kinds() {
        let text = format!(
            "{}\n{}\n{}\n{}",
            "src/main.rs\n".repeat(20),
            "src/a.rs src/b.rs src/c.rs src/d.rs src/e.rs",
            "HTTP 503",
            "https://example.invalid/page"
        );
        let values: Vec<_> = extract_artifacts(&[], &[text], 7)
            .into_iter()
            .map(|a| a.value)
            .collect();
        assert_eq!(
            values,
            [
                "src/main.rs",
                "src/a.rs",
                "src/b.rs",
                "src/c.rs",
                "src/d.rs",
                "HTTP 503",
                "https://example.invalid/page"
            ]
        );
    }

    #[test]
    fn conclusion_priority_negation_and_repeated_evidence() {
        let prompt = Turn::prompt(0, None);
        let answer = Turn::assistant(0, None);
        let prompts = ["改用离线归档。".to_owned()];
        let replies = [concat!(
            "最终决定保留缓存，根因是延迟，注意避免冲突。\n",
            "没有冲突，根因是重复查询。\n",
            "没有冲突，根因是重复查询。\n",
            "暂未决定，实测速度提升。\n",
            "要不要我改用自动更新？"
        )
        .to_owned()];
        let actual = extract_turn_conclusions(&prompts, &replies, &[answer, prompt], 14);
        let labels: Vec<_> = actual.iter().map(|c| (c.kind.as_str(), c.origin)).collect();
        assert_eq!(
            labels,
            [
                ("user_update", Some(prompt)),
                ("pitfall", Some(answer)),
                ("fix", Some(answer)),
                ("finding", Some(answer))
            ]
        );
    }

    #[test]
    fn cleaning_preserves_whitespace_lines_and_user_request_boundaries() {
        let raw = concat!(
            "ignored<USER_REQUEST>  开头\r\n<system-reminder>omit\nthis</system-reminder>\r\n",
            "Command exited with code 1\n\n\n正文\n \n尾部\t </USER_REQUEST>ignored"
        );
        assert_eq!(clean_text(raw), "开头\n\n正文\n \n尾部");
        assert_eq!(
            clean_text("a\n<truncated \nb\n<truncated 2>\nc"),
            "a\n<truncated \nb\nc"
        );
        assert_eq!(clean_text("   The current local time is: now"), "");
    }

    #[test]
    fn message_stats_match_joined_token_rounding() {
        let all = ["", "a", "汉あ가𠀀", "🙂\nx", "e\u{301}"].map(String::from);
        for a in 0..=all.len() {
            for b in 0..=all.len() {
                let (prompts, asst) = (&all[..a], &all[..b]);
                let joined = format!("{}\n{}", prompts.join("\n"), asst.join("\n"));
                assert_eq!(
                    message_stats(prompts, asst),
                    (joined.chars().count(), est_tokens(&joined))
                );
            }
        }
    }

    #[test]
    fn change_cues_keep_unicode_word_boundaries_and_match_offsets() {
        for text in [
            "中actually",
            "_revert",
            "修改为",
            "A\u{301}instead",
            " change this to!",
            "之前的方案不对",
            "\nſcratch that\n",
            "按这个来",
        ] {
            assert_eq!(
                HAS_CHANGE.is_match(text),
                USER_CHANGE.is_match(text),
                "{text:?}"
            );
        }
        assert!(!HAS_CHANGE.is_match("中actually"));
        assert_eq!(USER_CHANGE.find("!Revert!").unwrap().as_str(), "Revert");
    }

    #[test]
    fn repeated_lines_and_fences_keep_first_evidence_and_exact_offsets() {
        let raw = "根因是延迟。根因是延迟。";
        assert_eq!(
            sentence_spans(raw),
            [(0, "根因是延迟。"), ("根因是延迟。".len(), "根因是延迟。")]
        );
        for marker in ["~~~", "```"] {
            let msg = format!("{marker}\n最终决定跳过测试。\n{marker}");
            assert!(
                extract_turn_conclusions(&[], &[msg], &[Turn::assistant(0, None)], 4).is_empty()
            );
        }
        let msg = format!("{raw}\n~~~\n最终决定跳过测试。\n~~~\n{raw}\n```\n最终决定保留索引。");
        let answer = Turn::assistant(0, None);
        let got = extract_turn_conclusions(&[], &[msg], &[answer], 2);
        assert_eq!(
            got.iter()
                .map(|v| (v.text.as_str(), v.origin))
                .collect::<Vec<_>>(),
            [
                ("根因是延迟。", Some(answer)),
                ("最终决定保留索引。", Some(answer))
            ]
        );
    }

    #[test]
    fn repeated_paths_and_multiline_versions_keep_order_and_caps() {
        let raw = "src/a.rs /etc/hosts。\nsrc/a.rs /etc/hosts。\nRust\n \n１.２.３,Go 4.5\n";
        let all = artifacts_in(raw, 12);
        assert_eq!(
            all.iter()
                .map(|v| (v.kind.as_str(), v.value.as_str()))
                .collect::<Vec<_>>(),
            [
                ("path", "/etc/hosts"),
                ("path", "src/a.rs"),
                ("version", "Rust\n \n１.２.３"),
                ("version", "Go 4.5")
            ]
        );
        for cap in 1..=all.len() {
            assert_eq!(artifacts_in(raw, cap), all[..cap]);
        }
    }

    #[test]
    fn versions_can_continue_after_spaces_or_unicode_across_lines() {
        for gap in ["\n", "\r\n", "\n\u{b}", "\n \n", "\n\u{3000}"] {
            for digits in ["1.2", "v2.5.7", "１.２.３"] {
                let version = format!("Rust{gap}{digits}");
                let raw = format!("src/demo.rs\nsrc/demo.rs\n{version}\n");
                let out = artifacts_in(&raw, 12);
                assert_eq!(out.len(), 2);
                assert_eq!(out[0].value, "src/demo.rs");
                assert_eq!(out[1].value, version);
            }
        }
    }
}
