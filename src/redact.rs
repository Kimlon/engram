use aho_corasick::AhoCorasick;
use regex::Regex;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{LazyLock, OnceLock};

// v5 promoted the path in a shell directory test to an archive-wide secret.
pub const REDACT_RULES_VERSION: &str = "6";

// Keep the negative filter and each lazily compiled rule on exactly the
// same pattern strings. Most inputs never need the individual matchers.
macro_rules! secret_patterns {
    ($($name:ident = $pattern:literal;)+) => {
        $(static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());)+
        // The discriminants are the RegexSet slots, in the same order as
        // the patterns. Use the rule names in the capture pass below.
        #[allow(non_camel_case_types)]
        enum Rule { $($name),+ }
        const SECRET_PATTERNS: &[(Rule, &str)] = &[$((Rule::$name, $pattern)),+];
    };
}

secret_patterns! {
    PEM_RE = r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----";

    JWT_RE = r"(^|[^A-Za-z0-9_\-])(eyJ[A-Za-z0-9_\-]{10,}=*\.eyJ[A-Za-z0-9_\-]{10,}=*\.[A-Za-z0-9_\-]{10,}=*)";

    // Compact 5-part JWE token: header.encrypted_key.iv.ciphertext.tag
    JWE_RE = r"(^|[^A-Za-z0-9_\-])(eyJ[A-Za-z0-9_\-]{10,}=*\.[A-Za-z0-9_\-]*\.[A-Za-z0-9_\-]{10,}=*\.[A-Za-z0-9_\-]{10,}=*\.[A-Za-z0-9_\-]{10,}=*)";

    BEARER_RE = r"(?i)\b(Bearer\s+)([A-Za-z0-9._\-+/=]{16,})";

    BASIC_AUTH_RE = r"(?i)\b(Basic\s+)([A-Za-z0-9+/]{8,}={0,2})\b";

    // Allows empty usernames (e.g. `redis://:password@host`, `mongodb+srv://:pw@host`) and broad schemes.
    URI_CRED_RE = r"(?i)\b((?:postgres|postgresql|mysql|mariadb|mongodb|mongodb\+srv|redis|rediss|amqp|amqps|https?|ftps?|sftp|ssh|smtps?|ldaps?|wss?|clickhouse|mssql)://[^:\s/@]{0,64}:)([^@\s]{4,128})(@)";

    // Quoted KV values (handles spaces inside quotes like `password: "correct horse battery"`).
    // Boundary-anchored on key start so `pageToken` / `next_token` / `max_tokens` do not match `token`.
    KV_EN_QUOTED_DQ_RE = r#"(?i)(^|[^A-Za-z0-9_])(["']?(?:pass(?:word|wd)?|pwd|secret(?:[_-]?key)?|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|mysql_pwd|token)["']?\s*[:=]\s*)"([^"\r\n]{4,128})""#;

    KV_EN_QUOTED_SQ_RE = r#"(?i)(^|[^A-Za-z0-9_])(["']?(?:pass(?:word|wd)?|pwd|secret(?:[_-]?key)?|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|mysql_pwd|token)["']?\s*[:=]\s*)'([^'\r\n]{4,128})'"#;

    // Unquoted KV values; captures 1 trailing lookahead char (if any) so we can skip call/generic syntax
    // such as `token = tokenizer.encode(...)`, `password: Optional[str]`, `client_secret: Option<String>`.
    KV_EN_RE = r#"(?i)(^|[^A-Za-z0-9_])(["']?(?:pass(?:word|wd)?|pwd|secret(?:[_-]?key)?|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|mysql_pwd|token)["']?\s*[:=]\s*)(`?)([^\s,;，；"'`（）()|\[\]{}<>]{4,128})([(\[<]?)"#;

    // YAML block scalar secrets: `password: |\n  my-secret-value`
    KV_YAML_BLOCK_RE = r#"(?im)^([ \t]*(?:pass(?:word|wd)?|pwd|secret(?:[_-]?key)?|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|token)\s*:\s*[|>][+-]?\s*\r?\n)([ \t]+)([^\r\n]{4,128})"#;

    KV_CN_RE = r"(密码|口令|密钥|验证码)(\s*(?:是|为)?\s*[:：=]?\s*)([A-Za-z0-9!@#$%^&*._\-]{4,64})";

    // Require non-path boundary before admin/root/user AND require password-like value
    // so POSIX paths like `/home/user/project`, `user/README.md`, `root/app-1.py` are NEVER matched.
    USER_PASS_SLASH_RE = r"(?i)(^|[\s(,;\[])((?:admin|root|username|user))(\s*/\s*)([A-Za-z0-9!@#$%^&*._\-]{4,64})";

    // Note: masks 11-digit mainland CN mobile numbers starting with 13-19.
    // Uses non-alphanumeric boundaries so hex hashes (SHA-256, UUIDs, git commits) never false-match!
    PHONE_CN_RE = r"(^|[^0-9A-Za-z_])(1[3-9]\d{9})([^0-9A-Za-z_]|$)";

    FINDER_EN_RE = r#"(?i)(?:^|[^A-Za-z0-9_])["']?(?:pass(?:word|wd)?|pwd|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|mysql_pwd|secret(?:[_-]?key)?|token)["']?\s*[:=]\s*["'`]?([^\s,;，；"'`（）()|\[\]{}<>]{6,64})([(\[<]?)"#;

    FINDER_EN_QUOTED_RE = r#"(?i)(?:^|[^A-Za-z0-9_])["']?(?:pass(?:word|wd)?|pwd|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|mysql_pwd|secret(?:[_-]?key)?|token)["']?\s*[:=]\s*["']([^"'\r\n]{6,64})["']"#;

    FINDER_CN_RE = r"(?:密码|口令|密钥|验证码)\s*(?:是|为|[:：=])?\s*([A-Za-z0-9!@#$%^&*._\-]{6,64})";
}

// Prefix-style API keys. Group 1 is boundary prefix, group 2 is secret, optional group 3 is suffix.
const PREFIX_RULES: &[(&str, bool, &str)] = &[
    (
        r"(^|[^A-Za-z0-9])(sk-(?:proj-|ant-|live-|test-|or-v1-)?[A-Za-z0-9._\-]{12,})",
        true,
        "api_key_sk",
    ),
    (
        r"(^|[^A-Za-z0-9])((?:sk|rk|pk)_live_[A-Za-z0-9]{16,})",
        false,
        "api_key_stripe",
    ),
    (
        r"(^|[^A-Za-z0-9])(gh[pousr]_[A-Za-z0-9]{20,})",
        false,
        "api_key_github",
    ),
    (
        r"(^|[^A-Za-z0-9])(github_pat_[A-Za-z0-9_]{20,})",
        false,
        "api_key_github_pat",
    ),
    (
        r"(^|[^A-Za-z0-9])(glpat-[A-Za-z0-9_\-]{20,})",
        false,
        "api_key_gitlab",
    ),
    (
        r"(^|[^A-Za-z0-9])(whsec_[A-Za-z0-9_\-]{20,})",
        false,
        "api_key_webhook",
    ),
    (
        r"(^|[^A-Za-z0-9])((?:AKIA|ASIA)[0-9A-Z]{16})([^A-Z0-9]|$)",
        false,
        "api_key_aws",
    ),
    (
        r"(^|[^A-Za-z0-9])(AIza[0-9A-Za-z_\-]{20,})",
        false,
        "api_key_google",
    ),
    (
        r"(^|[^A-Za-z0-9])(xox[baprs]-[0-9A-Za-z\-]{10,})",
        false,
        "api_key_slack",
    ),
    (
        r"(^|[^A-Za-z0-9])(xapp-[0-9A-Za-z\-]{20,})",
        false,
        "api_key_slack_app",
    ),
    (
        r"(^|[^A-Za-z0-9])((?:hf_|gsk_|npm_)[A-Za-z0-9]{20,})",
        false,
        "api_key_provider",
    ),
    (
        r"(^|[^A-Za-z0-9])(pypi-[A-Za-z0-9_\-]{30,})",
        false,
        "api_key_pypi",
    ),
    (
        r"(^|[^A-Za-z0-9:])(\d{8,10}:[A-Za-z0-9_\-]{30,})([^A-Za-z0-9_\-]|$)",
        false,
        "api_key_telegram",
    ),
];

static PREFIX_RE: LazyLock<Vec<(Regex, bool, &'static str)>> = LazyLock::new(|| {
    PREFIX_RULES
        .iter()
        .map(|&(rule, check_digit, category)| (Regex::new(rule).unwrap(), check_digit, category))
        .collect()
});

// Group 2 is the nonempty value. Resume at its end, so a delimiter used to
// check its right boundary is still available as the next left boundary.
// captures_at keeps ^ anchored to the original input, including on retries.
fn bounded_values<'a>(
    re: &'a Regex,
    text: &'a str,
    require_digit: bool,
) -> impl Iterator<Item = regex::Match<'a>> {
    let mut start = 0;
    std::iter::from_fn(move || {
        let value = re.captures_at(text, start)?.get(2)?;
        start = value.end();
        Some(value)
    })
    .filter(move |v| !require_digit || v.as_str().bytes().any(|b| b.is_ascii_digit()))
}

fn mask_values(
    text: &mut Cow<'_, str>,
    re: &Regex,
    require_digit: bool,
    mask: impl Fn(&mut String, &str),
) {
    let mut out = String::new();
    let mut start = 0;
    for value in bounded_values(re, text, require_digit) {
        out.push_str(&text[start..value.start()]);
        mask(&mut out, value.as_str());
        start = value.end();
    }
    if start != 0 {
        out.push_str(&text[start..]);
        *text = Cow::Owned(out);
    }
}

/// One negative check for collection, redaction and lint. A positive always
/// goes through the original predicates in order. The global purge of
/// previously collected values runs separately, even after a negative.
static PATTERN_FILTER: OnceLock<Option<regex::RegexSet>> = OnceLock::new();

fn compile_pattern_filter() -> Option<regex::RegexSet> {
    let mut patterns = Vec::new();
    for pattern in SECRET_PATTERNS
        .iter()
        .map(|rule| rule.1)
        .chain(PREFIX_RULES.iter().map(|rule| rule.0))
    {
        // Unicode word boundaries force a slower engine on non-ASCII text.
        // For the auth and URI rules, omit only the outer assertions in this
        // probe. This can only add candidates. Retain Unicode case folding.
        if let Some(body) = pattern.strip_prefix(r"(?i)\b") {
            let core = body.strip_suffix(r"\b").unwrap_or(body);
            if core.ends_with('\\') {
                return None;
            }
            patterns.push(Cow::Owned(format!("(?i:{core})")));
        } else {
            patterns.push(Cow::Borrowed(pattern));
        }
    }
    // A compile limit must never disable the original checks.
    regex::RegexSet::new(patterns).ok()
}

// A short-lived reader often renders only a few ordinary fields. Defer
// compiling the full union until one of its mandatory fragments occurs.
// English key names all end in pass(word|wd)?, pwd, secret, key or token.
// Use the same Unicode folding, whitespace and decimal classes as the rules.
// Keep the per-rule witnesses below in sync when changing either list.
fn cold_candidate(text: &str) -> bool {
    static MARKERS: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(concat!(
            r"-----BEGIN |eyJ|://|(?i:bearer|basic)\s",
            r#"|(?i:pass(?:word|wd)?|pwd|secret|key|token)["']?\s*[:=]"#,
            r"|密码|口令|密钥|验证码|(?i:admin|root|user(?:name)?)\s*/|1[3-9]\d{9}",
            r"|sk-|_live_|gh[pousr]_|github_pat_|glpat-|whsec_|AKIA|ASIA|AIza",
            r"|xox|xapp-|hf_|gsk_|npm_|pypi-|\d{8}:",
        ))
        .ok()
    });
    MARKERS
        .as_ref()
        .is_none_or(|markers| markers.is_match(text))
}

fn pattern_candidate(text: &str) -> bool {
    !text.is_empty() && (PATTERN_FILTER.get().is_some() || cold_candidate(text))
}

fn may_match_pattern(text: &str) -> bool {
    pattern_candidate(text)
        && PATTERN_FILTER
            .get_or_init(compile_pattern_filter)
            .as_ref()
            .is_none_or(|re| re.is_match(text))
}

static IPV4_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{1,3}(?:\.\d{1,3}){3}$").unwrap());

static DOTTED_IDENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)+$").unwrap());

static ALGO_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:SHA|MD|AES|RSA|HMAC|TLS|SSL|UTF|HTTP|ECDSA|PBKDF|SCRYPT|ARGON|BCRYPT|JWT)[-_0-9A-Z.]*$").unwrap()
});

static PLACEHOLDER_VALUES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "true",
        "false",
        "none",
        "null",
        "undefined",
        "example",
        "placeholder",
        "your_api_key",
        "your-api-key",
        "your_token",
        "your-token",
        "your_password",
        "your-password",
        "changeme",
        "change_me",
        "change-me",
        "localhost",
        "127.0.0.1",
        "0.0.0.0",
        "redacted",
        "[redacted]",
    ]
    .into_iter()
    .collect()
});

// Type annotations / DDL keywords / common code identifiers that should NOT be redacted as unquoted KV values.
static CODE_TYPE_OR_DDL: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "optional",
        "option",
        "vec",
        "bytes",
        "string",
        "str",
        "int",
        "integer",
        "bigint",
        "number",
        "boolean",
        "bool",
        "float",
        "double",
        "text",
        "varchar",
        "char",
        "nvarchar",
        "blob",
        "json",
        "jsonb",
        "uuid",
        "interface",
        "unknown",
        "any",
        "never",
        "void",
        "object",
        "struct",
        "enum",
        "not",
        "null",
        "primary",
        "unique",
        "references",
        "required",
        "nullable",
        "secret",
        "password",
        "token",
        "string[]",
        "number[]",
    ]
    .into_iter()
    .collect()
});

static FILE_EXT_SUFFIXES: &[&str] = &[
    ".md", ".py", ".rs", ".js", ".ts", ".tsx", ".jsx", ".git", ".json", ".jsonl", ".yaml", ".yml",
    ".toml", ".txt", ".sh", ".go", ".java", ".c", ".cpp", ".h", ".html", ".css", ".sql", ".xml",
    ".csv", ".log", ".lock", ".env",
];

fn is_already_masked(v: &str) -> bool {
    let trimmed = v.trim_matches(|c| c == '"' || c == '\'' || c == '`');
    trimmed.is_empty()
        || trimmed.starts_with("***")
        || trimmed
            .chars()
            .all(|c| c == '*' || c == 'x' || c == 'X' || c == '.')
        || trimmed.starts_with('<')
        || trimmed.starts_with("${")
        || trimmed.starts_with("env:")
}

fn char_class_count(v: &str) -> usize {
    let mut classes = 0;
    if v.chars().any(|c| c.is_ascii_lowercase()) {
        classes += 1;
    }
    if v.chars().any(|c| c.is_ascii_uppercase()) {
        classes += 1;
    }
    if v.chars().any(|c| c.is_ascii_digit()) {
        classes += 1;
    }
    if v.chars().any(|c| !c.is_ascii_alphanumeric()) {
        classes += 1;
    }
    classes
}

fn looks_like_real_secret(v: &str) -> bool {
    if v.len() < 6 || v.len() > 64 {
        return false;
    }
    if is_already_masked(v) || IPV4_RE.is_match(v) {
        return false;
    }
    let low = v.to_ascii_lowercase();
    if PLACEHOLDER_VALUES.contains(low.as_str()) || CODE_TYPE_OR_DDL.contains(low.as_str()) {
        return false;
    }
    if low.starts_with("http://") || low.starts_with("https://") {
        return false;
    }
    // Reject dotted code identifiers (`os.getenv`, `req.body.password`) and uppercase algorithm names (`SHA-256`).
    if DOTTED_IDENT_RE.is_match(v) || ALGO_NAME_RE.is_match(v) {
        return false;
    }
    // Reject short pure-digit strings (like 6-digit OTP `123456` or port numbers) from GLOBAL purge;
    // they are still redacted in-place by `KV_CN_RE` / `KV_EN_RE` without poisoning unrelated timestamps/IDs.
    if v.chars().all(|c| c.is_ascii_digit()) && v.len() < 10 {
        return false;
    }
    // Reject common file names.
    if FILE_EXT_SUFFIXES.iter().any(|ext| low.ends_with(ext)) {
        return false;
    }
    let has_digit = v.chars().any(|c| c.is_ascii_digit());
    let has_sym = v.chars().any(|c| "!@#$%^&*._-+=/ ".contains(c));
    if !has_digit && !has_sym {
        return false;
    }
    // Require either >= 8 chars OR >= 3 character classes for shorter 6-7 char values (rejects `admin1`).
    v.len() >= 8 || char_class_count(v) >= 3
}

// The password finder can match the PWD portion of `test "$PWD" = /dir`.
// Exclude only a shell comparison from global collection. Keep masking the
// original line, and let actual credentials in any other message win.
fn shell_directory_test(text: &str, value: regex::Match<'_>) -> bool {
    if !value.as_str().starts_with('/') {
        return false;
    }
    static TEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:^|[\s;|&(`"'])(?:test|\[{1,2})[ \t]+"\$PWD"[ \t]+=[ \t]+["']?\z"#).unwrap()
    });
    // Bound the lookbehind even when a log line contains many assignments.
    let prefix = &text[..value.start()];
    let start = prefix.char_indices().rev().nth(64).map_or(0, |(i, _)| i);
    TEST.is_match_at(prefix, start)
}

/// Shared predicate for KV values so `redact_inplace` and `scan` have 100% identical semantics.
fn should_redact_kv_value(val: &str, quoted: bool, trailing: &str) -> bool {
    if is_already_masked(val) {
        return false;
    }
    // Unquoted value immediately followed by `(`, `[`, `<` is code (function call or generic type).
    if !quoted && !trailing.is_empty() {
        return false;
    }
    let low = val.to_ascii_lowercase();
    if PLACEHOLDER_VALUES.contains(low.as_str()) {
        return false;
    }
    if !quoted {
        if CODE_TYPE_OR_DDL.contains(low.as_str())
            || DOTTED_IDENT_RE.is_match(val)
            || ALGO_NAME_RE.is_match(val)
        {
            return false;
        }
        // Skip obvious shell variable expansions like `$MY_SECRET` or `%SECRET%`
        if val.starts_with('$') || (val.starts_with('%') && val.ends_with('%')) {
            return false;
        }
    }
    true
}

fn should_redact_bearer(tok: &str) -> bool {
    if is_already_masked(tok) {
        return false;
    }
    // Require JWT prefix OR at least one digit so English prose ("bearer responsibilities") is untouched.
    tok.starts_with("eyJ") || tok.chars().any(|c| c.is_ascii_digit())
}

fn should_redact_basic(tok: &str) -> bool {
    if is_already_masked(tok) {
        return false;
    }
    let low = tok.to_ascii_lowercase();
    if PLACEHOLDER_VALUES.contains(low.as_str()) {
        return false;
    }
    // Base64 of `user:pass` almost always has mixed case, digits, `+`, `/`, or trailing `=`.
    let classes = char_class_count(tok);
    tok.ends_with('=') || classes >= 2
}

/// Shared predicate for `admin/pass` slash credentials.
fn should_redact_slash_cred(val: &str) -> bool {
    if is_already_masked(val) {
        return false;
    }
    let low = val.to_ascii_lowercase();
    if PLACEHOLDER_VALUES.contains(low.as_str()) {
        return false;
    }
    // Never treat file paths like `user/README.md`, `root/app-1.py`, `user/project.git` as credentials.
    if FILE_EXT_SUFFIXES.iter().any(|ext| low.ends_with(ext)) {
        return false;
    }
    let has_digit = val.chars().any(|c| c.is_ascii_digit());
    let has_alpha = val.chars().any(|c| c.is_ascii_alphabetic());
    let has_pwd_sym = val.chars().any(|c| "!@#$%^&*".contains(c));
    (has_digit && has_alpha) || has_pwd_sym
}

/// Conservative prefilter for Redactor::collect on raw and replayed lines.
pub fn line_may_contain_secret_context(line: &str) -> bool {
    static NEEDLES: LazyLock<AhoCorasick> = LazyLock::new(|| {
        AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .build([
                "pass",
                "pwd",
                "secret",
                "token",
                "api_key",
                "api-key",
                "apikey",
                "access_key",
                "access-key",
                "accesskey",
                "private_key",
                "private-key",
                "privatekey",
                "private key",
                "bearer",
                "basic",
                // Non-ASCII equivalents of ASCII letters under regex's
                // Unicode case folding. The automaton folds ASCII only.
                "ſ",
                "K",
                "://",
                "eyj",
                "sk-",
                "sk_live_",
                "rk_live_",
                "pk_live_",
                "ghp_",
                "gho_",
                "ghu_",
                "ghs_",
                "ghr_",
                "github_pat_",
                "glpat-",
                "whsec_",
                "akia",
                "asia",
                "aiza",
                "xox",
                "xapp-",
                "hf_",
                "gsk_",
                "npm_",
                "pypi-",
                "密码",
                "口令",
                "密钥",
                "验证码",
            ])
            .expect("constant secret context patterns")
    });
    // Numeric provider IDs can also use Unicode decimal digits. A JSON
    // structural colon normally follows a quote, not a decimal digit.
    NEEDLES.is_match(line)
        || memchr::memchr_iter(b':', line.as_bytes()).any(|i| {
            i >= 8
                && line.as_bytes()[i - 8..i]
                    .iter()
                    .all(|b| b.is_ascii_digit() || !b.is_ascii())
        })
}

/// Thread-safe, deterministic redactor shared by build, recall, and lint.
#[derive(Default, Clone)]
pub struct Redactor {
    secrets: HashSet<String>,
    compiled: Option<CompiledSecrets>,
}

#[derive(Clone)]
struct CompiledSecrets {
    patterns: Vec<String>,
    // This only rejects non-matches. Real matches still use the same ordered
    // replacements, including overlaps between literal and encoded forms.
    matcher: Option<AhoCorasick>,
}

// Manual Debug implementation so `{:?}` or panic traces NEVER dump plaintext secrets!
impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field("secrets_count", &self.secrets.len())
            .field(
                "finalized",
                &(self.compiled.is_some() || self.secrets.is_empty()),
            )
            .finish()
    }
}

// Avoid allocating capture groups on a miss. Always check the exact regex
// against the current text, including all replacements made by earlier rules.
fn replace_if_matched(out: &mut Cow<'_, str>, re: &Regex, replacement: impl regex::Replacer) {
    if matches!(out, Cow::Borrowed(_)) && !re.is_match(out) {
        return;
    }
    if let Cow::Owned(updated) = re.replace_all(out, replacement) {
        *out = Cow::Owned(updated);
    }
}

impl Redactor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Collect strong-context secrets from raw text for global purging.
    pub fn collect(&mut self, text: &str) {
        if !pattern_candidate(text) {
            return;
        }
        // Preserve every individual capture and its original order, but
        // avoid rescanning the whole line for rules already known to miss.
        let matches = PATTERN_FILTER
            .get_or_init(compile_pattern_filter)
            .as_ref()
            .map(|re| re.matches(text));
        if matches.as_ref().is_some_and(|found| !found.matched_any()) {
            return;
        }
        let candidate = |index| matches.as_ref().is_none_or(|found| found.matched(index));
        macro_rules! captures {
            ($rule:ident) => {
                candidate(Rule::$rule as usize)
                    .then(|| $rule.captures_iter(text))
                    .into_iter()
                    .flatten()
            };
        }
        let prev_len = self.secrets.len();
        for cap in captures!(FINDER_EN_QUOTED_RE) {
            if let Some(m) = cap.get(1) {
                let v = m.as_str().trim();
                if looks_like_real_secret(v) && !shell_directory_test(text, m) {
                    self.secrets.insert(v.to_string());
                }
            }
        }
        for cap in captures!(FINDER_EN_RE) {
            let trailing = cap.get(2).map(|m| m.as_str()).unwrap_or("");
            if !trailing.is_empty() {
                continue;
            }
            if let Some(m) = cap.get(1) {
                let v = m
                    .as_str()
                    .trim_matches(|c: char| ".,;:，。）)【】[]\"'`".contains(c));
                if looks_like_real_secret(v) && !shell_directory_test(text, m) {
                    self.secrets.insert(v.to_string());
                }
            }
        }
        for cap in captures!(FINDER_CN_RE) {
            if let Some(m) = cap.get(1) {
                let v = m
                    .as_str()
                    .trim_matches(|c: char| ".,;:，。）)【】[]\"'`".contains(c));
                if looks_like_real_secret(v) {
                    self.secrets.insert(v.to_string());
                }
            }
        }
        for (i, (re, require_digit, _)) in PREFIX_RE.iter().enumerate() {
            if !candidate(SECRET_PATTERNS.len() + i) {
                continue;
            }
            for value in bounded_values(re, text, *require_digit) {
                self.secrets.insert(value.as_str().to_owned());
            }
        }
        for cap in captures!(URI_CRED_RE) {
            if let Some(pass) = cap.get(2) {
                let s = pass.as_str();
                if looks_like_real_secret(s) {
                    self.secrets.insert(s.to_string());
                }
            }
        }
        for cap in captures!(BEARER_RE) {
            if let Some(tok) = cap.get(2) {
                let s = tok.as_str();
                if should_redact_bearer(s) && s.len() <= 64 {
                    self.secrets.insert(s.to_string());
                }
            }
        }
        if self.secrets.len() != prev_len {
            self.compiled = None;
        }
    }

    fn variants(&self) -> Vec<String> {
        let mut items: Vec<_> = self.secrets.iter().collect();
        items.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        let mut patterns = Vec::with_capacity(items.len());
        for s in items {
            patterns.push(s.clone());
            patterns.extend(encoded_variants(s));
        }
        patterns
    }

    pub fn finalize(&mut self) {
        if self.compiled.is_none() && !self.secrets.is_empty() {
            let patterns = self.variants();
            // If an exceptionally large pattern set exceeds the automaton's
            // limits, keep the full literal replacement path.
            let matcher = AhoCorasick::new(&patterns).ok();
            self.compiled = Some(CompiledSecrets { patterns, matcher });
        }
    }

    pub fn secret_count(&self) -> usize {
        self.secrets.len()
    }

    pub fn has_secrets(&self) -> bool {
        !self.secrets.is_empty()
    }

    pub(crate) fn covers(&self, decoded: &Self) -> bool {
        decoded.secrets.is_subset(&self.secrets)
    }

    pub fn secrets_snapshot(&self) -> Vec<String> {
        let mut v: Vec<String> = self.secrets.iter().cloned().collect();
        v.sort();
        v
    }

    pub fn extend_secrets<I: IntoIterator<Item = String>>(&mut self, iter: I) {
        let prev = self.secrets.len();
        self.secrets.extend(iter);
        if self.secrets.len() != prev {
            self.compiled = None;
        }
    }

    /// Deterministic domain-separated SHA-256 fingerprint of the collected secret set (never stores plaintext).
    pub fn context_fingerprint(&self) -> String {
        self.context_fingerprint_with_salt("")
    }

    /// Per-KB salted fingerprint so persisted metadata cannot be offline-probed against common passwords.
    pub fn context_fingerprint_with_salt(&self, salt: &str) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"engram-redact-fp:");
        h.update(REDACT_RULES_VERSION.as_bytes());
        h.update(b":");
        h.update(salt.as_bytes());
        let mut sorted: Vec<&String> = self.secrets.iter().collect();
        sorted.sort();
        for s in sorted {
            h.update(b"|");
            h.update(s.as_bytes());
        }
        hex::encode(h.finalize())[..16].to_string()
    }

    pub fn merge_from(&mut self, other: &Redactor) {
        let prev = self.secrets.len();
        for s in &other.secrets {
            self.secrets.insert(s.clone());
        }
        if self.secrets.len() != prev {
            self.compiled = None;
        }
    }

    /// In-place pattern redaction (safe for structured fields).
    pub fn redact_inplace(text: &str) -> String {
        Self::redact_patterns(text).into_owned()
    }

    pub(crate) fn redact_owned(text: String) -> String {
        match Self::redact_patterns(&text) {
            Cow::Borrowed(_) => text,
            Cow::Owned(updated) => updated,
        }
    }

    fn redact_patterns(text: &str) -> Cow<'_, str> {
        if !may_match_pattern(text) {
            return Cow::Borrowed(text);
        }
        let mut out = PEM_RE.replace_all(text, "[REDACTED PRIVATE KEY]");

        replace_if_matched(&mut out, &URI_CRED_RE, |caps: &regex::Captures| {
            let pass = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if is_already_masked(pass) {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            } else {
                format!(
                    "{}***{}",
                    caps.get(1).map(|m| m.as_str()).unwrap_or(""),
                    caps.get(3).map(|m| m.as_str()).unwrap_or("")
                )
            }
        });

        replace_if_matched(&mut out, &JWE_RE, "${1}***");
        replace_if_matched(&mut out, &JWT_RE, "${1}***");

        replace_if_matched(&mut out, &BEARER_RE, |caps: &regex::Captures| {
            let tok = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if !should_redact_bearer(tok) {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            } else {
                format!("{}***", caps.get(1).map(|m| m.as_str()).unwrap_or(""))
            }
        });

        replace_if_matched(&mut out, &BASIC_AUTH_RE, |caps: &regex::Captures| {
            let tok = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if !should_redact_basic(tok) {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            } else {
                format!("{}***", caps.get(1).map(|m| m.as_str()).unwrap_or(""))
            }
        });

        for (re, require_digit, _) in PREFIX_RE.iter() {
            mask_values(&mut out, re, *require_digit, |s, _| s.push_str("***"));
        }

        replace_if_matched(&mut out, &KV_YAML_BLOCK_RE, |caps: &regex::Captures| {
            let head = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let indent = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let val = caps.get(3).map(|m| m.as_str()).unwrap_or("").trim();
            if !should_redact_kv_value(val, true, "") {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            } else {
                format!("{head}{indent}***")
            }
        });

        replace_if_matched(&mut out, &KV_EN_QUOTED_DQ_RE, |caps: &regex::Captures| {
            let lead = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let head = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let val = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            if !should_redact_kv_value(val, true, "") {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            } else {
                format!("{lead}{head}\"***\"")
            }
        });

        replace_if_matched(&mut out, &KV_EN_QUOTED_SQ_RE, |caps: &regex::Captures| {
            let lead = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let head = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let val = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            if !should_redact_kv_value(val, true, "") {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            } else {
                format!("{lead}{head}'***'")
            }
        });

        replace_if_matched(&mut out, &KV_EN_RE, |caps: &regex::Captures| {
            let lead = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let head = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let quote = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let val = caps.get(4).map(|m| m.as_str()).unwrap_or("");
            let trailing = caps.get(5).map(|m| m.as_str()).unwrap_or("");
            if !should_redact_kv_value(val, !quote.is_empty(), trailing) {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            } else {
                format!("{lead}{head}{quote}***{trailing}")
            }
        });

        replace_if_matched(&mut out, &KV_CN_RE, |caps: &regex::Captures| {
            let k = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let sep = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let val = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            if !should_redact_kv_value(val, false, "") {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            } else {
                format!("{k}{sep}***")
            }
        });

        replace_if_matched(&mut out, &USER_PASS_SLASH_RE, |caps: &regex::Captures| {
            let lead = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let k = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let sep = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let val = caps.get(4).map(|m| m.as_str()).unwrap_or("");
            if !should_redact_slash_cred(val) {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            } else {
                format!("{lead}{k}{sep}***")
            }
        });

        mask_values(&mut out, &PHONE_CN_RE, false, |s, phone| {
            s.extend(phone.chars().take(3));
            s.push_str("****");
            s.extend(phone.chars().skip(7));
        });

        out
    }

    fn redact_cow<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out = Self::redact_patterns(text);
        if text.is_empty() || self.secrets.is_empty() {
            return out;
        }
        let fallback;
        let patterns = if let Some(compiled) = &self.compiled {
            if compiled
                .matcher
                .as_ref()
                .is_some_and(|m| !m.is_match(out.as_ref()))
            {
                return out;
            }
            &compiled.patterns
        } else {
            fallback = self.variants();
            &fallback
        };
        for s in patterns {
            if out.contains(s) {
                out = Cow::Owned(out.replace(s, "***"));
            }
        }
        out
    }

    /// Full redaction: in-place patterns + global collected secret purge.
    pub fn redact(&self, text: &str) -> String {
        self.redact_cow(text).into_owned()
    }

    /// Page-safe redaction: handles BOM/CRLF/`...` YAML frontmatter, preserving YAML keys while
    /// applying full redaction (including global purge) to YAML values and markdown body.
    pub fn redact_page(&self, text: &str) -> String {
        let (bom, body_all) = if let Some(rest) = text.strip_prefix('\u{feff}') {
            ("\u{feff}", rest)
        } else {
            ("", text)
        };
        if let Some((head, body)) = split_frontmatter(body_all) {
            let mut page = String::with_capacity(text.len());
            page.push_str(bom);
            for segment in head.split_inclusive('\n') {
                let trimmed = segment.trim();
                if trimmed == "---" || trimmed == "..." || trimmed.is_empty() {
                    page.push_str(segment);
                    continue;
                }
                if let Some(colon) = segment.find(':') {
                    let key_part = &segment[..=colon];
                    let val_part = &segment[colon + 1..];
                    page.push_str(key_part);
                    page.push_str(&self.redact_cow(val_part));
                } else {
                    page.push_str(&self.redact_cow(segment));
                }
            }
            page.push_str(&self.redact_cow(body));
            return page;
        }
        if bom.is_empty() {
            return self.redact(body_all);
        }
        format!("{bom}{}", self.redact_cow(body_all))
    }

    /// Single-source-of-truth leak scanner sharing exact predicates with `redact_inplace`.
    /// Diagnostics NEVER echo secret prefixes or URI usernames — only category + count.
    pub fn scan(text: &str) -> Vec<String> {
        if !may_match_pattern(text) {
            return Vec::new();
        }
        let mut counts: HashMap<&'static str, usize> = HashMap::new();

        for _ in PEM_RE.find_iter(text) {
            *counts.entry("pem_private_key").or_insert(0) += 1;
        }
        for cap in URI_CRED_RE.captures_iter(text) {
            if let Some(pass) = cap.get(2) {
                if !is_already_masked(pass.as_str()) {
                    *counts.entry("uri_credential").or_insert(0) += 1;
                }
            }
        }
        for _ in JWE_RE.captures_iter(text) {
            *counts.entry("jwe").or_insert(0) += 1;
        }
        for _ in JWT_RE.captures_iter(text) {
            *counts.entry("jwt").or_insert(0) += 1;
        }
        for cap in BEARER_RE.captures_iter(text) {
            if let Some(m) = cap.get(2) {
                if should_redact_bearer(m.as_str()) {
                    *counts.entry("bearer_token").or_insert(0) += 1;
                }
            }
        }
        for cap in BASIC_AUTH_RE.captures_iter(text) {
            if let Some(m) = cap.get(2) {
                if should_redact_basic(m.as_str()) {
                    *counts.entry("basic_auth").or_insert(0) += 1;
                }
            }
        }
        for (re, require_digit, cat) in PREFIX_RE.iter() {
            let n = bounded_values(re, text, *require_digit).count();
            if n > 0 {
                counts.insert(cat, n);
            }
        }
        for cap in KV_YAML_BLOCK_RE.captures_iter(text) {
            if let Some(val) = cap.get(3) {
                if should_redact_kv_value(val.as_str().trim(), true, "") {
                    *counts.entry("kv_yaml_secret").or_insert(0) += 1;
                }
            }
        }
        for cap in KV_EN_QUOTED_DQ_RE.captures_iter(text) {
            if let Some(val) = cap.get(3) {
                if should_redact_kv_value(val.as_str(), true, "") {
                    *counts.entry("kv_en_secret").or_insert(0) += 1;
                }
            }
        }
        for cap in KV_EN_QUOTED_SQ_RE.captures_iter(text) {
            if let Some(val) = cap.get(3) {
                if should_redact_kv_value(val.as_str(), true, "") {
                    *counts.entry("kv_en_secret").or_insert(0) += 1;
                }
            }
        }
        for cap in KV_EN_RE.captures_iter(text) {
            let quote = cap.get(3).map(|m| m.as_str()).unwrap_or("");
            let val = cap.get(4).map(|m| m.as_str()).unwrap_or("");
            let trailing = cap.get(5).map(|m| m.as_str()).unwrap_or("");
            if should_redact_kv_value(val, !quote.is_empty(), trailing) {
                *counts.entry("kv_en_secret").or_insert(0) += 1;
            }
        }
        for cap in KV_CN_RE.captures_iter(text) {
            if let Some(val) = cap.get(3) {
                if should_redact_kv_value(val.as_str(), false, "") {
                    *counts.entry("kv_cn_secret").or_insert(0) += 1;
                }
            }
        }
        for cap in USER_PASS_SLASH_RE.captures_iter(text) {
            if let Some(val) = cap.get(4) {
                if should_redact_slash_cred(val.as_str()) {
                    *counts.entry("slash_credential").or_insert(0) += 1;
                }
            }
        }
        let phones = bounded_values(&PHONE_CN_RE, text, false).count();
        if phones > 0 {
            counts.insert("cn_phone", phones);
        }

        let mut out: Vec<String> = counts
            .into_iter()
            .map(|(cat, n)| format!("{cat}×{n}"))
            .collect();
        out.sort();
        out
    }

    /// Scan for BOTH pattern leaks AND any leaked values from this redactor's collected secret set.
    pub fn scan_with_collected(&self, text: &str) -> Vec<String> {
        let mut out = Self::scan(text);
        if self
            .compiled
            .as_ref()
            .and_then(|c| c.matcher.as_ref())
            .is_some_and(|m| !m.is_match(text))
        {
            return out;
        }
        // Preserve the count of distinct secrets even when a value occurs
        // repeatedly, or appears in both literal and encoded forms.
        let known_hits = self
            .secrets
            .iter()
            .filter(|s| text.contains(s.as_str()) || encoded_variants(s).any(|v| text.contains(&v)))
            .count();
        if known_hits > 0 {
            out.push(format!("collected_secret×{known_hits}"));
            out.sort();
        }
        out
    }
}

fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let first_nl = text.find('\n')?;
    let first_line = text[..first_nl].trim();
    if first_line != "---" {
        return None;
    }
    let mut offset = first_nl + 1;
    while offset < text.len() {
        let rem = &text[offset..];
        let next_nl = rem.find('\n');
        let line_len = next_nl.map(|i| i + 1).unwrap_or(rem.len());
        let line_trimmed = rem[..line_len].trim();
        offset += line_len;
        if line_trimmed == "---" || line_trimmed == "..." {
            return Some((&text[..offset], &text[offset..]));
        }
    }
    None
}

fn encoded_variants(s: &str) -> impl Iterator<Item = String> {
    let escaped =
        (s.contains('"') || s.contains('\\')).then(|| s.replace('\\', "\\\\").replace('"', "\\\""));
    let encoded = s
        .bytes()
        .any(|b| matches!(b, b'@' | b':' | b'/' | b'#' | b'%' | b'?' | b'&' | b' '))
        .then(|| url_encode_secret(s));
    escaped.into_iter().chain(encoded)
}

fn url_encode_secret(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod compiled_tests {
    use super::{line_may_contain_secret_context, Redactor};

    #[test]
    fn shell_pwd_tests_do_not_poison_workspace_names() {
        let dir = "/Users/demo/Documents/QuartzBox";
        for check in [
            format!(r#"test "$PWD" = {dir}"#),
            format!("cd /work && test \"$PWD\" = \"{dir}\"\n"),
            format!(r#"[ "$PWD" = '{dir}' ]"#),
            format!(r#"[[ "$PWD" = {dir} ]]"#),
        ] {
            let mut r = Redactor::new();
            r.collect(&check);
            r.finalize();
            assert_eq!(r.redact(dir), dir, "{check}");
            // The comparison remains masked in its own message. A separate
            // credential label still protects every other occurrence.
            assert!(!r.redact(&check).contains(dir));
            r.collect(&format!("password={dir}"));
            r.finalize();
            assert_eq!(r.redact(dir), "***");
        }
        let spaced = "/Users/demo/Project Files/example";
        let mut r = Redactor::new();
        r.collect(&format!(r#"test "$PWD" = "{spaced}""#));
        assert_eq!(r.redact(spaced), spaced);
        for key in ["pwd", "PWD", "MYSQL_PWD", "password", "token", "api_key"] {
            let mut r = Redactor::new();
            r.collect(&format!(r#"{key}="{dir}""#));
            assert_eq!(r.redact(dir), "***", "{key}");
        }
    }

    #[test]
    fn cold_filter_covers_every_rule_including_unicode_variants() {
        // These must exercise each actual rule even if another test has
        // already initialized the full union and bypassed the cold path.
        let witnesses = [
            "-----BEGIN PRIVATE KEY-----\ntest\n-----END PRIVATE KEY-----",
            "eyJ1111111111.eyJ3333333333.1234567890",
            "eyJ1111111111..1111111111.1234567890.1234567890",
            "BEARER\u{2003}SampleOnly123456789",
            "Baſic\tQUJDREVGRzEyMzQ1Ng==",
            "REDIS://:ForTest42@localhost",
            r#"api-Key = "ExampleOnly""#,
            "paſſwd\u{2003}: 'ExampleOnly'",
            "mysql_pwd=ExampleOnly",
            "client-ſecret: |\n  ExampleOnly",
            "口令为：ExampleOnly",
            "uſername\u{2003}/ExampleOnly",
            "电话 13١٢٣٤٥٦٧٨٩",
            "auth_toKen=ExampleOnly",
            r#""ſecret" = "Example Only""#,
            "验证码是ExampleOnly",
        ];
        assert_eq!(super::SECRET_PATTERNS.len(), witnesses.len());
        let filter = super::compile_pattern_filter().unwrap();
        for (i, ((_, rule), text)) in super::SECRET_PATTERNS.iter().zip(witnesses).enumerate() {
            assert!(filter.matches(text).matched(i));
            assert!(regex::Regex::new(rule).unwrap().is_match(text));
            assert!(super::cold_candidate(text));
            let mut r = Redactor::new();
            r.collect(text);
            assert!(!r.has_secrets() || line_may_contain_secret_context(text));
        }
        let prefixes = [
            "sk-",
            "pk_live_",
            "ghr_",
            "github_pat_",
            "glpat-",
            "whsec_",
            "ASIA",
            "AIza",
            "xoxr-",
            "xapp-",
            "npm_",
            "pypi-",
            "١٢٣٤٥٦٧٨:",
        ];
        assert_eq!(super::PREFIX_RULES.len(), prefixes.len());
        for (i, ((rule, _, _), prefix)) in super::PREFIX_RULES.iter().zip(prefixes).enumerate() {
            let n = if prefix == "ASIA" { 16 } else { 36 };
            let text = format!("{prefix}{}", "0".repeat(n));
            assert!(filter
                .matches(&text)
                .matched(super::SECRET_PATTERNS.len() + i));
            assert!(regex::Regex::new(rule).unwrap().is_match(&text));
            assert!(super::cold_candidate(&text));
            assert!(line_may_contain_secret_context(&text));
        }
        assert!(!super::cold_candidate(
            "/Users/demo/工作区\n第 138 条，核对令牌状态和 SQL 返回值。"
        ));
    }

    #[test]
    fn union_preserves_word_boundaries_unicode_and_separate_collected_values() {
        assert!(super::PATTERN_FILTER
            .get_or_init(super::compile_pattern_filter)
            .is_some());
        assert!(!super::may_match_pattern("普通话题 normal text 2026"));
        for text in [
            "BEARER\u{2003}SampleOnly123456789",
            "Baſic QUJDREVGRzEyMzQ1Ng==",
            "REDIS://:ForTest42@localhost",
            "password: |\n  ForTest42!",
            "密码是ForTest42!",
            "电话 13١٢٣٤٥٦٧٨٩",
        ] {
            assert!(super::may_match_pattern(text));
            assert!(!Redactor::scan(text).is_empty());
        }
        // The coarse union accepts these, but the actual Unicode boundary
        // assertions still reject the adjacent letter.
        for text in [
            "文Bearer SampleOnly123456789",
            "Basic QUJDREVGRzEyMzQ1Ng文",
            "文redis://:ForTest42@localhost",
        ] {
            assert!(super::may_match_pattern(text));
            assert!(Redactor::scan(text).is_empty());
            assert_eq!(Redactor::redact_inplace(text), text);
            let mut collector = Redactor::new();
            collector.collect(text);
            assert!(!collector.has_secrets());
        }
        let mut r = Redactor::new();
        r.collect("password=SampleOnly42!");
        r.finalize();
        assert!(!super::may_match_pattern("SampleOnly42!"));
        assert_eq!(r.redact("SampleOnly42!"), "***");
        assert_eq!(
            r.scan_with_collected("SampleOnly42!"),
            ["collected_secret×1"]
        );
    }

    #[test]
    fn scan_counts_each_collected_value_once_across_encoded_forms() {
        let mut r = Redactor::new();
        r.extend_secrets(["Has@Slash/09".into(), r#"Has"Quote\09"#.into()]);
        for compiled in [false, true] {
            if compiled {
                r.finalize();
            }
            let encoded = r#"Has%40Slash%2F09 Has\"Quote\\09"#;
            assert_eq!(r.scan_with_collected(encoded), ["collected_secret×2"]);
            assert_eq!(
                r.scan_with_collected("Has@Slash/09 Has%40Slash%2F09 Has@Slash/09"),
                ["collected_secret×1"]
            );
            assert!(r.scan_with_collected(&r.redact(encoded)).is_empty());
            assert!(r.scan_with_collected("no match").is_empty());
        }
    }

    #[test]
    fn compiled_purge_keeps_encoded_variants_and_rebuilds_after_mutation() {
        let mut r = Redactor::new();
        r.extend_secrets(
            [
                "TestValue987",
                "TestValue987-long",
                "Has@Slash/09",
                r#"Has"Quote\09"#,
            ]
            .map(str::to_owned),
        );
        let example = r#"TestValue987-long Has%40Slash%2F09 Has\"Quote\\09"#;
        let fallback = r.redact(example);
        assert_eq!(fallback, "*** *** ***");
        r.finalize();
        assert_eq!(r.redact(example), fallback);
        assert_eq!(r.redact("nonmatching text"), "nonmatching text");
        r.extend_secrets(["AddedAfterCompilation42".into()]);
        assert_eq!(r.redact("AddedAfterCompilation42"), "***");
        r.finalize();
        assert_eq!(r.redact("AddedAfterCompilation42"), "***");
        r.collect("password=SecondUpdate42!");
        assert!(!r.redact("SecondUpdate42!").contains("SecondUpdate42"));
        assert!(!format!("{r:?}").contains("TestValue987"));
    }

    #[test]
    fn context_filter_matches_mixed_case_and_chinese() {
        for marker in [
            "PaSsWoRd",
            "私有密钥",
            "API_KEY",
            "XoXb-",
            "口令",
            "://",
            "BeArEr ",
            "Bearer\t",
            "Bearer\n",
            "accessKey",
            "privatekey",
            "paſſword",
            "auth_toKen",
        ] {
            assert!(line_may_contain_secret_context(marker), "{marker}");
        }
        assert!(!line_may_contain_secret_context(
            "ordinary output without markers"
        ));
    }
}
