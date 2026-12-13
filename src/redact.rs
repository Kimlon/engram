use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::LazyLock;

pub const REDACT_RULES_VERSION: &str = "3";

static PEM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----")
        .unwrap()
});

static JWT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(^|[^A-Za-z0-9_\-])(eyJ[A-Za-z0-9_\-]{10,}=*\.eyJ[A-Za-z0-9_\-]{10,}=*\.[A-Za-z0-9_\-]{10,}=*)",
    )
    .unwrap()
});

// Compact 5-part JWE token: header.encrypted_key.iv.ciphertext.tag
static JWE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(^|[^A-Za-z0-9_\-])(eyJ[A-Za-z0-9_\-]{10,}=*\.[A-Za-z0-9_\-]*\.[A-Za-z0-9_\-]{10,}=*\.[A-Za-z0-9_\-]{10,}=*\.[A-Za-z0-9_\-]{10,}=*)",
    )
    .unwrap()
});

static BEARER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(Bearer\s+)([A-Za-z0-9._\-+/=]{16,})").unwrap());

static BASIC_AUTH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(Basic\s+)([A-Za-z0-9+/]{8,}={0,2})\b").unwrap());

// Allows empty usernames (e.g. `redis://:password@host`, `mongodb+srv://:pw@host`) and broad schemes.
static URI_CRED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b((?:postgres|postgresql|mysql|mariadb|mongodb|mongodb\+srv|redis|rediss|amqp|amqps|https?|ftps?|sftp|ssh|smtps?|ldaps?|wss?|clickhouse|mssql)://[^:\s/@]{0,64}:)([^@\s]{4,128})(@)",
    )
    .unwrap()
});

// Prefix-style API keys. Group 1 is boundary prefix, group 2 is secret, optional group 3 is suffix.
static PREFIX_RE: LazyLock<Vec<(Regex, bool, &'static str)>> = LazyLock::new(|| {
    vec![
        (
            Regex::new(
                r"(^|[^A-Za-z0-9])(sk-(?:proj-|ant-|live-|test-|or-v1-)?[A-Za-z0-9._\-]{12,})",
            )
            .unwrap(),
            true,
            "api_key_sk",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])((?:sk|rk|pk)_live_[A-Za-z0-9]{16,})").unwrap(),
            false,
            "api_key_stripe",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])(gh[pousr]_[A-Za-z0-9]{20,})").unwrap(),
            false,
            "api_key_github",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])(github_pat_[A-Za-z0-9_]{20,})").unwrap(),
            false,
            "api_key_github_pat",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])(glpat-[A-Za-z0-9_\-]{20,})").unwrap(),
            false,
            "api_key_gitlab",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])(whsec_[A-Za-z0-9_\-]{20,})").unwrap(),
            false,
            "api_key_webhook",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])((?:AKIA|ASIA)[0-9A-Z]{16})([^A-Z0-9]|$)").unwrap(),
            false,
            "api_key_aws",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])(AIza[0-9A-Za-z_\-]{20,})").unwrap(),
            false,
            "api_key_google",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])(xox[baprs]-[0-9A-Za-z\-]{10,})").unwrap(),
            false,
            "api_key_slack",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])(xapp-[0-9A-Za-z\-]{20,})").unwrap(),
            false,
            "api_key_slack_app",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])((?:hf_|gsk_|npm_)[A-Za-z0-9]{20,})").unwrap(),
            false,
            "api_key_provider",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9])(pypi-[A-Za-z0-9_\-]{30,})").unwrap(),
            false,
            "api_key_pypi",
        ),
        (
            Regex::new(r"(^|[^A-Za-z0-9:])(\d{8,10}:[A-Za-z0-9_\-]{30,})([^A-Za-z0-9_\-]|$)")
                .unwrap(),
            false,
            "api_key_telegram",
        ),
    ]
});

// Quoted KV values (handles spaces inside quotes like `password: "correct horse battery"`).
// Boundary-anchored on key start so `pageToken` / `next_token` / `max_tokens` do not match `token`.
static KV_EN_QUOTED_DQ_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(^|[^A-Za-z0-9_])(["']?(?:pass(?:word|wd)?|pwd|secret(?:[_-]?key)?|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|mysql_pwd|token)["']?\s*[:=]\s*)"([^"\r\n]{4,128})""#,
    )
    .unwrap()
});

static KV_EN_QUOTED_SQ_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(^|[^A-Za-z0-9_])(["']?(?:pass(?:word|wd)?|pwd|secret(?:[_-]?key)?|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|mysql_pwd|token)["']?\s*[:=]\s*)'([^'\r\n]{4,128})'"#,
    )
    .unwrap()
});

// Unquoted KV values; captures 1 trailing lookahead char (if any) so we can skip call/generic syntax
// such as `token = tokenizer.encode(...)`, `password: Optional[str]`, `client_secret: Option<String>`.
static KV_EN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(^|[^A-Za-z0-9_])(["']?(?:pass(?:word|wd)?|pwd|secret(?:[_-]?key)?|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|mysql_pwd|token)["']?\s*[:=]\s*)(`?)([^\s,;，；"'`（）()|\[\]{}<>]{4,128})([(\[<]?)"#,
    )
    .unwrap()
});

// YAML block scalar secrets: `password: |\n  my-secret-value`
static KV_YAML_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?im)^([ \t]*(?:pass(?:word|wd)?|pwd|secret(?:[_-]?key)?|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|token)\s*:\s*[|>][+-]?\s*\r?\n)([ \t]+)([^\r\n]{4,128})"#,
    )
    .unwrap()
});

static KV_CN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(密码|口令|密钥|验证码)(\s*(?:是|为)?\s*[:：=]?\s*)([A-Za-z0-9!@#$%^&*._\-]{4,64})",
    )
    .unwrap()
});

// Require non-path boundary before admin/root/user AND require password-like value
// so POSIX paths like `/home/user/project`, `user/README.md`, `root/app-1.py` are NEVER matched.
static USER_PASS_SLASH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|[\s(,;\[])((?:admin|root|username|user))(\s*/\s*)([A-Za-z0-9!@#$%^&*._\-]{4,64})",
    )
    .unwrap()
});

// Note: masks 11-digit mainland CN mobile numbers starting with 13-19.
// Uses non-alphanumeric boundaries so hex hashes (SHA-256, UUIDs, git commits) never false-match!
static PHONE_CN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(^|[^0-9A-Za-z_])(1[3-9]\d)\d{4}(\d{4})([^0-9A-Za-z_]|$)").unwrap()
});

static FINDER_EN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:^|[^A-Za-z0-9_])["']?(?:pass(?:word|wd)?|pwd|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|mysql_pwd|secret(?:[_-]?key)?|token)["']?\s*[:=]\s*["'`]?([^\s,;，；"'`（）()|\[\]{}<>]{6,64})([(\[<]?)"#,
    )
    .unwrap()
});

static FINDER_EN_QUOTED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:^|[^A-Za-z0-9_])["']?(?:pass(?:word|wd)?|pwd|api[_-]?key|access[_-]?key|auth[_-]?token|client[_-]?secret|private[_-]?key|mysql_pwd|secret(?:[_-]?key)?|token)["']?\s*[:=]\s*["']([^"'\r\n]{6,64})["']"#,
    )
    .unwrap()
});

static FINDER_CN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:密码|口令|密钥|验证码)\s*(?:是|为|[:：=])?\s*([A-Za-z0-9!@#$%^&*._\-]{6,64})")
        .unwrap()
});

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

/// Quick byte-level prefilter synced with ALL redaction/collection rules.
pub fn line_may_contain_secret_context(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    low.contains("pass")
        || low.contains("pwd")
        || low.contains("secret")
        || low.contains("token")
        || low.contains("api_key")
        || low.contains("api-key")
        || low.contains("apikey")
        || low.contains("access_key")
        || low.contains("access-key")
        || low.contains("private_key")
        || low.contains("private-key")
        || low.contains("private key")
        || low.contains("bearer ")
        || low.contains("basic ")
        || low.contains("://")
        || low.contains("eyj")
        || low.contains("sk-")
        || low.contains("sk_live_")
        || low.contains("rk_live_")
        || low.contains("pk_live_")
        || low.contains("ghp_")
        || low.contains("gho_")
        || low.contains("ghu_")
        || low.contains("ghs_")
        || low.contains("ghr_")
        || low.contains("github_pat_")
        || low.contains("glpat-")
        || low.contains("whsec_")
        || low.contains("akia")
        || low.contains("asia")
        || low.contains("aiza")
        || low.contains("xox")
        || low.contains("xapp-")
        || low.contains("hf_")
        || low.contains("gsk_")
        || low.contains("npm_")
        || low.contains("pypi-")
        || line.contains("密码")
        || line.contains("口令")
        || line.contains("密钥")
        || line.contains("验证码")
}

/// Thread-safe, deterministic redactor shared by build, recall, and lint.
#[derive(Default, Clone)]
pub struct Redactor {
    secrets: HashSet<String>,
    sorted_secrets: Vec<String>,
}

// Manual Debug implementation so `{:?}` or panic traces NEVER dump plaintext secrets!
impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field("secrets_count", &self.secrets.len())
            .field(
                "finalized",
                &(!self.sorted_secrets.is_empty() || self.secrets.is_empty()),
            )
            .finish()
    }
}

impl Redactor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Collect strong-context secrets from raw text for global purging.
    pub fn collect(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let prev_len = self.secrets.len();
        for cap in FINDER_EN_QUOTED_RE.captures_iter(text) {
            if let Some(m) = cap.get(1) {
                let v = m.as_str().trim();
                if looks_like_real_secret(v) {
                    self.secrets.insert(v.to_string());
                }
            }
        }
        for cap in FINDER_EN_RE.captures_iter(text) {
            let trailing = cap.get(2).map(|m| m.as_str()).unwrap_or("");
            if !trailing.is_empty() {
                continue;
            }
            if let Some(m) = cap.get(1) {
                let v = m
                    .as_str()
                    .trim_matches(|c: char| ".,;:，。）)【】[]\"'`".contains(c));
                if looks_like_real_secret(v) {
                    self.secrets.insert(v.to_string());
                }
            }
        }
        for cap in FINDER_CN_RE.captures_iter(text) {
            if let Some(m) = cap.get(1) {
                let v = m
                    .as_str()
                    .trim_matches(|c: char| ".,;:，。）)【】[]\"'`".contains(c));
                if looks_like_real_secret(v) {
                    self.secrets.insert(v.to_string());
                }
            }
        }
        for (re, require_digit, _) in PREFIX_RE.iter() {
            for cap in re.captures_iter(text) {
                if let Some(m) = cap.get(2) {
                    let s = m.as_str();
                    if !*require_digit || s.chars().any(|c| c.is_ascii_digit()) {
                        self.secrets.insert(s.to_string());
                    }
                }
            }
        }
        for cap in URI_CRED_RE.captures_iter(text) {
            if let Some(pass) = cap.get(2) {
                let s = pass.as_str();
                if looks_like_real_secret(s) {
                    self.secrets.insert(s.to_string());
                }
            }
        }
        for cap in BEARER_RE.captures_iter(text) {
            if let Some(tok) = cap.get(2) {
                let s = tok.as_str();
                if should_redact_bearer(s) && s.len() <= 64 {
                    self.secrets.insert(s.to_string());
                }
            }
        }
        if self.secrets.len() != prev_len {
            self.sorted_secrets.clear();
        }
    }

    pub fn finalize(&mut self) {
        let mut items: Vec<String> = self.secrets.iter().cloned().collect();
        items.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        self.sorted_secrets = items;
    }

    pub fn secret_count(&self) -> usize {
        self.secrets.len()
    }

    pub fn has_secrets(&self) -> bool {
        !self.secrets.is_empty()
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
            self.sorted_secrets.clear();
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
        format!("{:x}", h.finalize())[..16].to_string()
    }

    pub fn merge_from(&mut self, other: &Redactor) {
        let prev = self.secrets.len();
        for s in &other.secrets {
            self.secrets.insert(s.clone());
        }
        if self.secrets.len() != prev {
            self.sorted_secrets.clear();
        }
    }

    /// In-place pattern redaction (safe for structured fields).
    pub fn redact_inplace(text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut out = PEM_RE
            .replace_all(text, "[REDACTED PRIVATE KEY]")
            .into_owned();

        out = URI_CRED_RE
            .replace_all(&out, |caps: &regex::Captures| {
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
            })
            .into_owned();

        out = JWE_RE.replace_all(&out, "${1}***").into_owned();
        out = JWT_RE.replace_all(&out, "${1}***").into_owned();

        out = BEARER_RE
            .replace_all(&out, |caps: &regex::Captures| {
                let tok = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                if !should_redact_bearer(tok) {
                    caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
                } else {
                    format!("{}***", caps.get(1).map(|m| m.as_str()).unwrap_or(""))
                }
            })
            .into_owned();

        out = BASIC_AUTH_RE
            .replace_all(&out, |caps: &regex::Captures| {
                let tok = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                if !should_redact_basic(tok) {
                    caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
                } else {
                    format!("{}***", caps.get(1).map(|m| m.as_str()).unwrap_or(""))
                }
            })
            .into_owned();

        for (re, require_digit, _) in PREFIX_RE.iter() {
            out = re
                .replace_all(&out, |caps: &regex::Captures| {
                    let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                    let key = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                    let suffix = caps.get(3).map(|m| m.as_str()).unwrap_or("");
                    if *require_digit && !key.chars().any(|c| c.is_ascii_digit()) {
                        caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
                    } else {
                        format!("{prefix}***{suffix}")
                    }
                })
                .into_owned();
        }

        out = KV_YAML_BLOCK_RE
            .replace_all(&out, |caps: &regex::Captures| {
                let head = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let indent = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let val = caps.get(3).map(|m| m.as_str()).unwrap_or("").trim();
                if !should_redact_kv_value(val, true, "") {
                    caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
                } else {
                    format!("{head}{indent}***")
                }
            })
            .into_owned();

        out = KV_EN_QUOTED_DQ_RE
            .replace_all(&out, |caps: &regex::Captures| {
                let lead = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let head = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let val = caps.get(3).map(|m| m.as_str()).unwrap_or("");
                if !should_redact_kv_value(val, true, "") {
                    caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
                } else {
                    format!("{lead}{head}\"***\"")
                }
            })
            .into_owned();

        out = KV_EN_QUOTED_SQ_RE
            .replace_all(&out, |caps: &regex::Captures| {
                let lead = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let head = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let val = caps.get(3).map(|m| m.as_str()).unwrap_or("");
                if !should_redact_kv_value(val, true, "") {
                    caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
                } else {
                    format!("{lead}{head}'***'")
                }
            })
            .into_owned();

        out = KV_EN_RE
            .replace_all(&out, |caps: &regex::Captures| {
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
            })
            .into_owned();

        out = KV_CN_RE
            .replace_all(&out, |caps: &regex::Captures| {
                let k = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let sep = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let val = caps.get(3).map(|m| m.as_str()).unwrap_or("");
                if !should_redact_kv_value(val, false, "") {
                    caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
                } else {
                    format!("{k}{sep}***")
                }
            })
            .into_owned();

        out = USER_PASS_SLASH_RE
            .replace_all(&out, |caps: &regex::Captures| {
                let lead = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let k = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let sep = caps.get(3).map(|m| m.as_str()).unwrap_or("");
                let val = caps.get(4).map(|m| m.as_str()).unwrap_or("");
                if !should_redact_slash_cred(val) {
                    caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
                } else {
                    format!("{lead}{k}{sep}***")
                }
            })
            .into_owned();

        out = PHONE_CN_RE
            .replace_all(&out, "${1}${2}****${3}${4}")
            .into_owned();

        out
    }

    fn purge_collected(&self, mut out: String) -> String {
        let mut fallback_items: Vec<&String> = Vec::new();
        let slice: &[String] = if !self.sorted_secrets.is_empty() {
            &self.sorted_secrets
        } else {
            fallback_items = self.secrets.iter().collect();
            fallback_items.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            &[]
        };

        let mut replace_secret = |s: &str| {
            if out.contains(s) {
                out = out.replace(s, "***");
            }
            // Also purge JSON-escaped variant if secret contains quotes or backslashes.
            if s.contains('"') || s.contains('\\') {
                let esc = s.replace('\\', "\\\\").replace('"', "\\\"");
                if out.contains(esc.as_str()) {
                    out = out.replace(esc.as_str(), "***");
                }
            }
            // Also purge percent-encoded variant if secret contains URL-reserved chars.
            if s.bytes()
                .any(|b| matches!(b, b'@' | b':' | b'/' | b'#' | b'%' | b'?' | b'&' | b' '))
            {
                let enc = url_encode_secret(s);
                if enc != s && out.contains(enc.as_str()) {
                    out = out.replace(enc.as_str(), "***");
                }
            }
        };

        if !slice.is_empty() {
            for s in slice {
                replace_secret(s.as_str());
            }
        } else {
            for s in fallback_items {
                replace_secret(s.as_str());
            }
        }
        out
    }

    /// Full redaction: in-place patterns + global collected secret purge.
    pub fn redact(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let out = Self::redact_inplace(text);
        self.purge_collected(out)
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
            let mut clean_head = String::with_capacity(head.len());
            for segment in head.split_inclusive('\n') {
                let trimmed = segment.trim();
                if trimmed == "---" || trimmed == "..." || trimmed.is_empty() {
                    clean_head.push_str(segment);
                    continue;
                }
                if let Some(colon) = segment.find(':') {
                    let key_part = &segment[..=colon];
                    let val_part = &segment[colon + 1..];
                    clean_head.push_str(key_part);
                    clean_head.push_str(&self.redact(val_part));
                } else {
                    clean_head.push_str(&self.redact(segment));
                }
            }
            return format!("{bom}{clean_head}{}", self.redact(body));
        }
        format!("{bom}{}", self.redact(body_all))
    }

    /// Single-source-of-truth leak scanner sharing exact predicates with `redact_inplace`.
    /// Diagnostics NEVER echo secret prefixes or URI usernames — only category + count.
    pub fn scan(text: &str) -> Vec<String> {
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
            for cap in re.captures_iter(text) {
                if let Some(m) = cap.get(2) {
                    let s = m.as_str();
                    if !*require_digit || s.chars().any(|c| c.is_ascii_digit()) {
                        *counts.entry(cat).or_insert(0) += 1;
                    }
                }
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
        for _ in PHONE_CN_RE.captures_iter(text) {
            *counts.entry("cn_phone").or_insert(0) += 1;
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
        let mut known_hits = 0usize;
        for s in &self.secrets {
            if text.contains(s.as_str()) {
                known_hits += 1;
            }
        }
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
