use jieba_rs::Jieba;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

static STRIP_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?s)```.*?```").unwrap(),
        Regex::new(r"`[^`\n]{1,120}`").unwrap(),
        Regex::new(r"https?://\S+").unwrap(),
        Regex::new(r#"[A-Za-z]:\\[^\s"'<>|，。；）】]+"#).unwrap(),
        Regex::new(r"(?:/[\w.\-]+){2,}/?").unwrap(),
        Regex::new(r"~/[\w.\-/]+").unwrap(),
        Regex::new(r"\b[0-9a-fA-F]{12,}\b").unwrap(),
        Regex::new(r"\b\d+(?:\.\d+)?\s*(?:GB|MB|KB|TB|ms|px|mm|cm|kg)\b").unwrap(),
    ]
});

static ASCII_IDENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[A-Za-z][A-Za-z0-9_\-\.]{1,40}").unwrap());

// Standalone ports, HTTP status codes, and hex error codes (e.g. `8080`, `404`, `0x80070005`).
static NUM_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:0x[0-9a-fA-F]{2,16}|\d{2,10})\b").unwrap());

static KEEP_POS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "n", "ns", "nt", "nz", "nr", "ng", "l", "i", "eng", "j", "s", "f", "x",
    ]
    .into_iter()
    .collect()
});

static GENERIC_CN: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "数据", "模型", "设备", "员工", "孩子", "指南", "系统", "文件", "时间", "内容", "功能",
        "方法", "方案", "问题", "需求", "项目", "页面", "界面", "布局", "图片", "视频", "文案",
        "文章", "代码", "程序", "软件", "硬件", "网络", "服务", "配置", "目录", "版本", "环境",
        "电脑", "手机", "表格", "文档", "今天", "明天", "昨天", "现在", "一下", "一个", "这个",
        "那个", "什么", "怎么", "可以", "需要", "应该", "已经", "还是", "东西", "事情", "地方",
        "情况", "部分", "方面", "结果", "原因", "影响", "作用", "意义", "价值", "方式", "过程",
        "步骤", "思路", "想法", "资料", "信息", "工作", "视图", "相关", "时候", "之后", "之前",
        "下面", "上面", "这里", "那里", "智能", "技能", "平台", "工具", "名字", "全体", "全部",
        "主体", "主线", "目标", "效果", "体验", "操作", "动作", "对话", "会话", "任务", "消息",
    ]
    .into_iter()
    .collect()
});

static VERB_CN: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "查找", "查询", "查看", "检查", "检测", "安装", "创建", "新建", "建立", "控制", "显示",
        "统计", "制作", "生成", "更新", "设计", "修改", "删除", "添加", "优化", "测试", "打开",
        "关闭", "确认", "分析", "整理", "处理", "实现", "完成", "扫描", "绘制", "打印", "询问",
        "了解", "注册", "适配", "清理", "计算", "对比", "比较", "修复", "排查", "搭建", "开发",
        "执行", "继续", "保持", "取消", "定制", "转译", "推荐", "讨论", "评估", "落地", "迁移",
        "备份", "恢复", "部署", "调试", "运行", "启动", "停止", "上传", "下载", "导入", "导出",
        "转换", "提取", "合并", "拆分", "替换", "重写", "改写", "精简", "扩展", "升级", "降级",
        "回滚", "提交", "推送", "拉取", "克隆", "判断", "定位", "核实", "验证", "复现", "记录",
        "汇总", "归纳", "补充", "说明", "介绍", "解释", "演示", "展示", "呈现", "输出", "快速",
        "简单", "最简", "完整", "统一", "集中", "批量", "自动", "手动", "当前", "最新", "历史",
        "主要", "核心", "帮我", "帮忙", "看看", "试试",
    ]
    .into_iter()
    .collect()
});

// Pure English function words & conversational filler ONLY — technical terms like
// `result`, `option`, `vec`, `map`, `list`, `int`, `str`, `debug`, `error`, `test`, `build`,
// `https`, `self`, `super`, `async` remain 100% searchable in FTS5!
static STOP_EN: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "the", "and", "for", "that", "this", "with", "from", "have", "has", "had", "are", "was",
        "were", "will", "would", "could", "should", "can", "not", "but", "you", "your", "our",
        "their", "its", "all", "any", "some", "into", "out", "about", "more", "when", "where",
        "which", "what", "how", "why", "who", "also", "just", "only", "very", "then", "than",
        "here", "there", "please", "thanks", "thank", "need", "want", "like", "know", "think",
        "look", "see", "try", "still", "already", "now", "use", "used", "using", "make", "made",
        "one", "two", "first", "last", "been", "being", "does", "did", "doing", "doesn", "isn",
        "wasn", "aren", "weren", "don", "won", "couldn", "shouldn", "wouldn", "haven", "hasn",
        "hadn", "they", "them", "these", "those", "such", "each", "other", "much", "many",
    ]
    .into_iter()
    .collect()
});

// Additional generic programming/filesystem words excluded from becoming standalone wiki topic buckets
// (unless explicitly listed in `domain_words`), while still fully indexed for FTS5 search!
static TOPIC_STOP_EN: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "get", "set", "run", "running", "add", "added", "new", "old", "next", "file", "files",
        "line", "lines", "code", "data", "item", "items", "value", "values", "type", "types",
        "name", "names", "true", "false", "null", "none", "void", "return", "const", "let", "var",
        "pub", "def", "class", "struct", "impl", "enum", "fn", "func", "function", "import",
        "export", "async", "await", "match", "else", "while", "break", "continue", "self", "super",
        "print", "println", "string", "str", "int", "bool", "float", "vec", "dict", "list", "map",
        "option", "result", "error", "errors", "info", "warn", "debug", "help", "check", "update",
        "create", "delete", "change", "fix", "fixed", "test", "tests", "build", "work", "works",
        "http", "https", "www", "com", "org", "net", "html", "json", "yaml", "toml", "txt", "md",
        "src", "dist", "bin", "lib", "tmp", "usr", "etc", "opt", "home", "users", "path", "dir",
        "e.g", "i.e",
    ]
    .into_iter()
    .collect()
});

static SHORT_TECH_ALLOW: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "ai", "3d", "ui", "ux", "os", "pc", "kb", "db", "io", "ip", "go", "js", "ts", "py", "rs",
        "ci", "cd", "pr", "qa", "ml", "dl", "rl", "kv", "vm", "s3", "gc",
    ]
    .into_iter()
    .collect()
});

static INTERROG_CN: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "是不是",
        "有没有",
        "能不能",
        "可不可以",
        "要不要",
        "对不对",
        "行不行",
        "为什么",
        "怎么样",
        "如何",
        "是否",
    ]
    .into_iter()
    .collect()
});

// A conversational particle alone is still searchable. In a longer question
// it shouldn't retrieve a session solely because it says "那个" or "哪些".
pub(crate) fn question_filler(term: &str) -> bool {
    INTERROG_CN.contains(term)
        || matches!(
            term,
            "哪个"
                | "哪些"
                | "哪份"
                | "哪次"
                | "哪种"
                | "是哪个"
                | "是多少"
                | "什么"
                | "怎么"
                | "哪里"
                | "多少"
                | "几个"
                | "那个"
                | "这个"
                | "上次"
                | "当时"
                | "之前"
                | "之后"
                | "后来"
                | "最后"
                | "原来"
                | "还要"
                | "可不"
                | "到底"
        )
}

const CJK_BIGRAM_STOP_CHARS: &str = "的了在是有不这就人我他她它们与和或也都很么呢吧啊吗着过得地被把让给对从到以于为之而其但并及若如请帮";

/// Tightly scoped bilingual synonym cliques (avoids conflating distinct technical concepts).
const BUILTIN_SYNONYMS: &[&[&str]] = &[
    &[
        "鉴权",
        "认证",
        "登录态",
        "auth",
        "authentication",
        "oauth",
        "jwt",
        "sso",
    ],
    &["授权", "权限控制", "authorization", "rbac", "acl"],
    &["缓存", "cache", "caching"],
    &["数据库", "database", "db"],
    &["postgres", "postgresql", "psql"],
    &["容器", "镜像", "docker", "dockerfile"],
    &["k8s", "kubernetes"],
    &["性能", "提速", "perf", "performance", "benchmark"],
    &["延迟", "latency", "ttft"],
    &["吞吐", "throughput", "qps"],
    &["部署", "发布", "上线", "deploy", "deployment", "release"],
    &["打包", "安装包", "发行包", "installer", "packaging"],
    &["调试", "debugging", "debugger", "debug"],
    &["技能", "skill", "skills"],
    &["提交号", "提交哈希", "commit", "commits"],
    &[
        "报错",
        "故障",
        "异常",
        "崩溃",
        "踩坑",
        "排查",
        "bug",
        "crash",
        "panic",
        "exception",
        "troubleshoot",
    ],
    &[
        "搜索",
        "检索",
        "召回",
        "全文",
        "search",
        "retrieval",
        "recall",
        "fts",
        "fts5",
        "bm25",
    ],
    &["并发", "多线程", "concurrency", "multithreading"],
    &["并行", "parallel", "parallelism"],
    &["异步", "async", "asynchronous"],
    &[
        "脱敏",
        "密钥",
        "凭据",
        "隐私",
        "泄露",
        "redact",
        "redaction",
        "secret",
        "credential",
        "api_key",
        "apikey",
        "leak",
    ],
    &["跨域", "cors"],
    &["证书", "tls", "ssl", "https"],
    &[
        "单测",
        "集成测试",
        "回归测试",
        "unittest",
        "pytest",
        "vitest",
    ],
    &["重构", "refactor", "refactoring"],
    &[
        "监控",
        "链路",
        "告警",
        "observability",
        "metrics",
        "tracing",
        "telemetry",
    ],
    &["知识库", "档案", "archive", "engram"],
    &["沙箱", "sandbox"],
    &["图谱", "实体", "聚类", "graph", "entity", "clustering"],
];

static GLOBAL_JIEBA: LazyLock<Arc<Jieba>> = LazyLock::new(|| Arc::new(Jieba::new()));
static CUSTOM_JIEBA_CACHE: LazyLock<Mutex<HashMap<Vec<String>, Arc<Jieba>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone)]
pub struct ExpandedQuery {
    pub raw: String,
    pub primary_terms: Vec<String>,
    pub synonym_terms: Vec<String>,
}

pub(crate) struct QueryConcept {
    pub terms: Vec<String>,
    pub exact_symbol: bool,
}

impl QueryConcept {
    pub(crate) fn matches(&self, folded: &str) -> bool {
        self.terms.iter().any(|term| {
            if !self.exact_symbol {
                return folded.contains(term);
            }
            let ident = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
            folded.match_indices(term).any(|(at, _)| {
                !folded[..at].ends_with(ident) && !folded[at + term.len()..].starts_with(ident)
            })
        })
    }
}

pub struct Tokenizer {
    jieba: Arc<Jieba>,
    synonym_map: HashMap<String, Vec<String>>,
    domain_words_lower: HashSet<String>,
}

impl Tokenizer {
    pub fn new(domain_words: &[String], custom_synonyms: &[Vec<String>]) -> Self {
        let mut clean_domain: Vec<String> = domain_words
            .iter()
            .map(|w| w.trim().to_string())
            .filter(|w| !w.is_empty())
            .collect();
        clean_domain.sort();
        clean_domain.dedup();

        let jieba = if clean_domain.is_empty() {
            Arc::clone(&GLOBAL_JIEBA)
        } else {
            let mut cache = CUSTOM_JIEBA_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = cache.get(&clean_domain) {
                Arc::clone(existing)
            } else {
                let mut j = Jieba::new();
                for w in &clean_domain {
                    j.add_word(w, Some(10_000), Some("nz"));
                }
                let arc = Arc::new(j);
                if cache.len() < 16 {
                    cache.insert(clean_domain.clone(), Arc::clone(&arc));
                }
                arc
            }
        };

        let domain_words_lower: HashSet<String> =
            clean_domain.iter().map(|w| w.to_lowercase()).collect();

        // Build custom synonyms FIRST so custom mappings always take top priority ahead of built-ins!
        let mut synonym_map: HashMap<String, Vec<String>> = HashMap::new();

        let normalize_syn_list = |terms: &[String]| -> Vec<String> {
            let mut norm = Vec::new();
            for s in terms {
                let t = s.trim().to_lowercase();
                if !t.is_empty() && !norm.contains(&t) {
                    norm.push(t.clone());
                }
                // Also include compact form for compound synonyms like `api_key` -> `apikey`
                if t.contains('_') || t.contains('-') {
                    let compact = t.replace(['_', '-'], "");
                    if compact.len() >= 3 && !norm.contains(&compact) {
                        norm.push(compact);
                    }
                }
            }
            norm
        };

        for clique in custom_synonyms {
            let norm = normalize_syn_list(clique);
            for t in &norm {
                let entry = synonym_map.entry(t.clone()).or_default();
                for other in &norm {
                    if other != t && !entry.contains(other) {
                        entry.push(other.clone());
                    }
                }
            }
        }
        for clique in BUILTIN_SYNONYMS {
            let owned: Vec<String> = clique.iter().map(|s| s.to_string()).collect();
            let norm = normalize_syn_list(&owned);
            for t in &norm {
                let entry = synonym_map.entry(t.clone()).or_default();
                for other in &norm {
                    if other != t && !entry.contains(other) {
                        entry.push(other.clone());
                    }
                }
            }
        }

        Self {
            jieba,
            synonym_map,
            domain_words_lower,
        }
    }

    fn jieba(&self) -> &Jieba {
        &self.jieba
    }

    pub fn strip_noise(text: &str) -> String {
        let mut out = text.to_string();
        for re in STRIP_RES.iter() {
            out = re.replace_all(&out, " ").into_owned();
        }
        out
    }

    /// Split CamelCase, snake_case, kebab-case, and dotted identifiers into searchable tokens.
    pub fn split_identifier(ident: &str) -> Vec<String> {
        let mut out = Vec::new();
        let lower_full = ident.to_ascii_lowercase();
        if lower_full.len() >= 2 {
            out.push(lower_full.clone());
        }

        for part in ident.split(['_', '-', '.', ':']) {
            if part.is_empty() {
                continue;
            }
            let chars: Vec<char> = part.chars().collect();
            let mut start = 0usize;
            for i in 1..chars.len() {
                let prev = chars[i - 1];
                let curr = chars[i];
                let next = chars.get(i + 1).copied();
                let boundary = (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
                    || (prev.is_ascii_alphabetic() && curr.is_ascii_digit())
                    || (prev.is_ascii_digit() && curr.is_ascii_alphabetic())
                    || (prev.is_ascii_uppercase()
                        && curr.is_ascii_uppercase()
                        && next.map(|n| n.is_ascii_lowercase()).unwrap_or(false));
                if boundary {
                    let seg: String = chars[start..i].iter().collect();
                    let low = seg.to_ascii_lowercase();
                    if low.len() >= 2 && low != lower_full && !out.contains(&low) {
                        out.push(low);
                    }
                    start = i;
                }
            }
            let tail: String = chars[start..].iter().collect();
            let low = tail.to_ascii_lowercase();
            if low.len() >= 2 && low != lower_full && !out.contains(&low) {
                out.push(low);
            }
        }
        out
    }

    /// Shared core tokenizer used by BOTH FTS5 indexing and query expansion.
    /// Emits CJK bigrams ONLY for OOV fragments (consecutive single-char jieba cuts) with
    /// stop-character filtering, preventing 2-char word TF doubling and stopword bigram floods!
    pub fn tokenize_units(&self, text: &str, include_oov_bigrams: bool) -> Vec<String> {
        if text.is_empty() {
            return Vec::new();
        }
        let mut tokens: Vec<String> = Vec::with_capacity(text.len() / 3 + 8);
        let jieba = self.jieba();

        // 1. CJK words via jieba search mode + track consecutive 1-char CJK OOV fragments
        let mut oov_cjk_run: Vec<char> = Vec::new();
        let flush_oov = |run: &mut Vec<char>, out: &mut Vec<String>| {
            if include_oov_bigrams && run.len() >= 2 {
                for pair in run.windows(2).take(256) {
                    if !CJK_BIGRAM_STOP_CHARS.contains(pair[0])
                        && !CJK_BIGRAM_STOP_CHARS.contains(pair[1])
                    {
                        out.push(pair.iter().collect());
                    }
                }
            }
            run.clear();
        };

        for token in jieba.cut_for_search(text, true) {
            let trimmed = token.word.trim();
            if trimmed.is_empty() {
                flush_oov(&mut oov_cjk_run, &mut tokens);
                continue;
            }
            let chars: Vec<char> = trimmed.chars().collect();
            let has_cjk = chars.iter().any(|&c| is_cjk(c));
            if has_cjk && chars.len() >= 2 {
                flush_oov(&mut oov_cjk_run, &mut tokens);
                tokens.push(trimmed.to_lowercase());
            } else if chars.len() == 1 && is_cjk(chars[0]) {
                oov_cjk_run.push(chars[0]);
            } else {
                flush_oov(&mut oov_cjk_run, &mut tokens);
            }
        }
        flush_oov(&mut oov_cjk_run, &mut tokens);

        // 2. Single-pass code-aware ASCII identifier extraction
        for m in ASCII_IDENT_RE.find_iter(text) {
            for sub in Self::split_identifier(m.as_str()) {
                if sub.len() >= 2 && !STOP_EN.contains(sub.as_str()) {
                    tokens.push(sub);
                }
            }
        }

        // 3. Standalone numeric / hex tokens (ports `8080`, HTTP `404`, hex `0x80070005`)
        for m in NUM_TOKEN_RE.find_iter(text) {
            tokens.push(m.as_str().to_ascii_lowercase());
        }

        tokens
    }

    /// Space-separated normalized tokens for SQLite FTS5 indexing (preserves legitimate TF!).
    pub fn tokenize_for_fts(&self, text: &str) -> String {
        self.tokenize_units(text, true).join(" ")
    }

    /// High-precision topic/entity term extraction (preserves lowercase technical English!).
    pub fn extract_topic_terms(&self, text: &str) -> HashMap<String, usize> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        if text.is_empty() {
            return counts;
        }
        let cleaned = Self::strip_noise(text);
        let jieba = self.jieba();

        for tag in jieba.tag(&cleaned, true) {
            let w = tag.word.trim();
            if w.is_empty() || w.is_ascii() {
                continue;
            }
            if !KEEP_POS.contains(tag.tag) || w.chars().count() < 2 {
                continue;
            }
            if !self.is_valid_cn_topic(w) {
                continue;
            }
            *counts.entry(w.to_string()).or_insert(0) += 1;
        }

        for m in ASCII_IDENT_RE.find_iter(&cleaned) {
            let raw = m.as_str();
            let low = raw.to_ascii_lowercase();
            // Skip long multi-underscore verb function identifiers like `parse_http_response` as topic buckets
            if low.matches('_').count() >= 2 && !self.domain_words_lower.contains(&low) {
                continue;
            }
            if self.is_valid_en_topic(&low) {
                *counts.entry(normalize_en_display(raw)).or_insert(0) += 1;
            }
        }

        counts
    }

    pub fn is_valid_en_topic(&self, low: &str) -> bool {
        if low.is_empty() || low.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        if self.domain_words_lower.contains(low) {
            return true;
        }
        if STOP_EN.contains(low) || TOPIC_STOP_EN.contains(low) {
            return false;
        }
        if SHORT_TECH_ALLOW.contains(low) {
            return true;
        }
        if low.len() < 3 || low.len() > 28 {
            return false;
        }
        let alpha_cnt = low.chars().filter(|c| c.is_ascii_alphabetic()).count();
        alpha_cnt >= 2
    }

    pub fn is_valid_cn_topic(&self, w: &str) -> bool {
        let len = w.chars().count();
        if !(2..=12).contains(&len) {
            return false;
        }
        if self.domain_words_lower.contains(&w.to_lowercase()) {
            return true;
        }
        if GENERIC_CN.contains(w) || VERB_CN.contains(w) || INTERROG_CN.contains(w) {
            return false;
        }
        // Modal particles anywhere disqualify a topic; structural particles (`的`/`了`/`着`)
        // only disqualify at word boundaries so legitimate nouns like `地址`, `本地`, `过滤`, `值得` survive!
        if w.chars().any(|c| "啥吗呢吧啊呗嘛么呀啦".contains(c)) {
            return false;
        }
        let first = w.chars().next().unwrap_or(' ');
        let last = w.chars().last().unwrap_or(' ');
        if "的了着".contains(first) || "的了着".contains(last) {
            return false;
        }
        for suffix in ["一下", "一些", "一点", "一样", "时候", "之后", "之前"] {
            if w.ends_with(suffix) {
                return false;
            }
        }
        true
    }

    /// Expand a bounded user query using pooled term allocation so long queries keep BOTH head
    /// and tail keywords instead of losing tail terms to raw sentence pieces!
    pub fn expand_query(&self, raw: &str) -> ExpandedQuery {
        let bounded: String = raw.trim().chars().take(512).collect();
        let mut seen_primary: HashSet<String> = HashSet::new();
        let mut word_pool: Vec<String> = Vec::new();
        let mut phrase_pool: Vec<String> = Vec::new();
        let mut oov_pool: Vec<String> = Vec::new();

        // 1. Core jieba words + ASCII identifiers + standalone numbers (same pipeline as FTS index)
        for tok in self.tokenize_units(&bounded, false) {
            if !GENERIC_CN.contains(tok.as_str())
                && !VERB_CN.contains(tok.as_str())
                && seen_primary.insert(tok.clone())
            {
                word_pool.push(tok);
            }
        }
        // Jieba can split a dictionary term such as 登录态 in a continuous
        // question. Recover those roots before expanding their translations.
        if bounded.chars().any(is_cjk) {
            let mut compounds: Vec<_> = self
                .synonym_map
                .keys()
                .filter(|t| t.chars().all(is_cjk) && !seen_primary.contains(*t))
                .filter_map(|t| bounded.find(t).map(|at| (at, t)))
                .collect();
            compounds.sort_unstable();
            for (_, term) in compounds {
                seen_primary.insert(term.clone());
                word_pool.push(term.clone());
            }
        }
        // If all words were generic/verb CN, allow them back so the query isn't empty
        if word_pool.is_empty() {
            for tok in self.tokenize_units(&bounded, false) {
                if seen_primary.insert(tok.clone()) {
                    word_pool.push(tok);
                }
            }
        }

        // 2. Short explicit user phrases (<= 6 chars) not already covered
        for piece in
            bounded.split(|c: char| c.is_whitespace() || ",，、;；:：()[]{}\"'*".contains(c))
        {
            let p = piece.trim();
            if p.is_empty() {
                continue;
            }
            let low = p.to_lowercase();
            let char_len = p.chars().count();
            if p.chars().any(is_cjk) {
                if (2..=6).contains(&char_len) && seen_primary.insert(low.clone()) {
                    phrase_pool.push(low);
                }
            } else if low.len() >= 2 && !STOP_EN.contains(low.as_str()) {
                for sub in Self::split_identifier(p) {
                    if sub.len() >= 2
                        && !STOP_EN.contains(sub.as_str())
                        && seen_primary.insert(sub.clone())
                    {
                        phrase_pool.push(sub);
                    }
                }
            }
        }

        // 3. OOV CJK bigrams (same rule as index)
        for tok in self.tokenize_units(&bounded, true) {
            if seen_primary.insert(tok.clone()) {
                oov_pool.push(tok);
            }
        }

        // Assemble balanced final primary list (max 18): preserve head + tail of `word_pool` (up to 12),
        // then up to 4 phrases, then up to 4 OOV bigrams!
        let mut primary: Vec<String> = Vec::new();
        if word_pool.len() <= 12 {
            primary.extend(word_pool);
        } else {
            // Keep first 8 + last 4 so tail keywords in long queries are NEVER lost!
            primary.extend(word_pool.iter().take(8).cloned());
            primary.extend(word_pool.iter().skip(word_pool.len() - 4).cloned());
        }
        for p in phrase_pool.into_iter().take(4) {
            if primary.len() >= 16 {
                break;
            }
            primary.push(p);
        }
        for o in oov_pool.into_iter().take(4) {
            if primary.len() >= 18 {
                break;
            }
            primary.push(o);
        }

        // Keep internal dots in identifiers but drop sentence punctuation.
        if primary.iter().any(|term| term.ends_with('.')) {
            seen_primary.clear();
            primary.retain_mut(|term| {
                term.truncate(term.trim_end_matches('.').len());
                !term.is_empty() && seen_primary.insert(term.clone())
            });
        }

        let keep = |term: &String| {
            !question_filler(term)
                || self.domain_words_lower.contains(term)
                || self.synonym_map.contains_key(term)
        };
        if primary.iter().any(keep) {
            primary.retain(keep);
        }

        // Identifiers are split for recall, but a numeric fragment of an
        // identifier must not match unrelated ports, dates or status codes.
        // Keep the full symbol and numbers explicitly supplied on their own.
        if bounded.bytes().any(|b| b.is_ascii_alphabetic()) {
            primary.retain(|term| {
                !term.bytes().all(|b| b.is_ascii_digit())
                    || bounded
                        .split(|c: char| {
                            !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.')
                        })
                        .any(|s| s.trim_matches(['.', '-']) == term)
            });
        }

        // Fallback if query was a single CJK char or pure stopword
        if primary.is_empty() && !bounded.is_empty() {
            let fallback: String = bounded.chars().take(64).collect::<String>().to_lowercase();
            primary.push(fallback);
        }
        primary.truncate(18);

        let mut synonyms: Vec<String> = Vec::new();
        let mut seen_syn: HashSet<String> = primary.iter().cloned().collect();
        for term in &primary {
            if let Some(syns) = self.synonym_map.get(term) {
                for s in syns.iter().take(10) {
                    if seen_syn.insert(s.clone()) {
                        synonyms.push(s.clone());
                        if synonyms.len() >= 20 {
                            break;
                        }
                    }
                }
            }
            if synonyms.len() >= 20 {
                break;
            }
        }

        ExpandedQuery {
            raw: bounded,
            primary_terms: primary,
            synonym_terms: synonyms,
        }
    }

    /// One vote per non-overlapping word, not per Jieba subword, identifier
    /// component or translation. The original expanded pool still drives recall.
    pub(crate) fn concepts(&self, query: &ExpandedQuery, synonyms: bool) -> Vec<QueryConcept> {
        let low = query.raw.to_lowercase();
        let mut spans = Vec::new();
        for word in &query.primary_terms {
            if word.chars().any(is_cjk) {
                if !self.synonym_map.contains_key(word)
                    && (GENERIC_CN.contains(word.as_str())
                        || VERB_CN.contains(word.as_str())
                        || INTERROG_CN.contains(word.as_str())
                        || self.jieba().cut(word, true).len() > 1)
                {
                    continue;
                }
            } else if !word
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                continue;
            }
            spans.extend(low.match_indices(word).map(|(pos, _)| (pos, word)));
        }
        spans.sort_unstable_by_key(|(pos, word)| (*pos, std::cmp::Reverse(word.len())));
        let mut groups = Vec::new();
        let mut end = 0;
        let mut used = HashSet::new();
        for (pos, root) in spans {
            if pos < end {
                continue;
            }
            end = pos + root.len();
            if !used.insert(root) {
                continue;
            }
            let exact_symbol = root.is_ascii()
                && (root.contains(['.', '_', '-'])
                    || root.starts_with("0x")
                    || root.bytes().all(|b| b.is_ascii_digit())
                    || ASCII_IDENT_RE.find_iter(&query.raw).any(|m| {
                        let token = m.as_str().trim_end_matches('.');
                        token.eq_ignore_ascii_case(root) && Self::split_identifier(token).len() > 1
                    }));
            let mut terms = vec![root.clone()];
            if !exact_symbol && synonyms {
                // Adjacent custom and built-in cliques may share a query word.
                // Traverse only explicit query roots and already selected aliases.
                let mut i = 0;
                while let Some(word) = terms.get(i) {
                    i += 1;
                    if !query.primary_terms.contains(word) {
                        continue;
                    }
                    if let Some(aliases) = self.synonym_map.get(word) {
                        for alias in aliases {
                            if (query.primary_terms.contains(alias)
                                || query.synonym_terms.contains(alias))
                                && used.insert(alias)
                            {
                                terms.push(alias.clone());
                            }
                        }
                    }
                }
            }
            if !root.is_ascii() {
                for term in &query.primary_terms {
                    if root.contains(term) && used.insert(term) {
                        terms.push(term.clone());
                    }
                }
            }
            groups.push(QueryConcept {
                terms,
                exact_symbol,
            });
        }
        groups
    }

    pub fn synonyms_of(&self, term: &str) -> Vec<String> {
        self.synonym_map
            .get(&term.to_lowercase())
            .cloned()
            .unwrap_or_default()
    }
}

/// Covers CJK Unified, Ext-A, Compatibility, Ext-B, Hiragana/Katakana, and Hangul.
pub fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
        || ('\u{3400}'..='\u{4dbf}').contains(&c)
        || ('\u{f900}'..='\u{faff}').contains(&c)
        || ('\u{20000}'..='\u{2a6df}').contains(&c)
        || ('\u{3040}'..='\u{30ff}').contains(&c)
        || ('\u{ac00}'..='\u{d7af}').contains(&c)
}

fn normalize_en_display(raw: &str) -> String {
    let has_upper = raw.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = raw.chars().any(|c| c.is_ascii_lowercase());
    if has_upper && (has_lower || raw.len() <= 6) {
        raw.to_string()
    } else {
        raw.to_ascii_lowercase()
    }
}
