mod dictionary;
mod format;
mod hmm;
mod lexicon;
mod pos;
mod probability;
use lexicon::{Lexicon, Mode};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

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

static GLOBAL_JIEBA: LazyLock<Arc<Lexicon>> = LazyLock::new(|| Arc::new(Lexicon::new(&[])));
static CUSTOM_JIEBA_CACHE: LazyLock<Mutex<HashMap<Vec<String>, Arc<Lexicon>>>> =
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

type Synonyms = HashMap<String, Vec<String>>;
static BUILTIN_MAP: LazyLock<Arc<Synonyms>> =
    LazyLock::new(|| Arc::new(Tokenizer::build_synonyms(&[])));

pub struct Tokenizer {
    jieba: OnceLock<Arc<Lexicon>>,
    domain_words: Vec<String>,
    synonym_map: Arc<Synonyms>,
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

        let domain_words_lower: HashSet<String> =
            clean_domain.iter().map(|w| w.to_lowercase()).collect();

        let synonym_map = if custom_synonyms.is_empty() {
            Arc::clone(&BUILTIN_MAP)
        } else {
            Arc::new(Self::build_synonyms(custom_synonyms))
        };
        Self {
            jieba: OnceLock::new(),
            domain_words: clean_domain,
            synonym_map,
            domain_words_lower,
        }
    }

    fn build_synonyms(custom_synonyms: &[Vec<String>]) -> Synonyms {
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

        synonym_map
    }

    fn jieba(&self) -> &Lexicon {
        self.jieba.get_or_init(|| {
            if self.domain_words.is_empty() {
                return Arc::clone(&GLOBAL_JIEBA);
            }
            let mut cache = CUSTOM_JIEBA_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = cache.get(&self.domain_words) {
                return Arc::clone(existing);
            }
            let arc = Arc::new(Lexicon::new(&self.domain_words));
            if cache.len() < 16 {
                cache.insert(self.domain_words.clone(), Arc::clone(&arc));
            }
            arc
        })
    }

    pub fn strip_noise(text: &str) -> String {
        let mut out = text.to_string();
        for re in STRIP_RES.iter() {
            if let std::borrow::Cow::Owned(cleaned) = re.replace_all(&out, " ") {
                out = cleaned;
            }
        }
        out
    }

    /// Split CamelCase, snake_case, kebab-case, and dotted identifiers into searchable tokens.
    pub fn split_identifier(ident: &str) -> Vec<String> {
        let mut parts = Vec::new();
        Self::identifier(ident, &ident.to_ascii_lowercase(), &mut |part| {
            parts.push(part.to_owned())
        });
        parts
    }

    // ASCII folding preserves byte offsets. Keep the original spelling for
    // boundary detection, and deduplicate only within the current identifier.
    fn identifier(ident: &str, lower: &str, emit: &mut dyn FnMut(&str)) {
        if ident.len() < 2 {
            return;
        }
        emit(lower);
        let mut seen = Vec::new();
        let mut push = |start: usize, end: usize| {
            if end - start >= 2 && end - start != ident.len() {
                let part = &lower[start..end];
                if !seen.contains(&part) {
                    seen.push(part);
                    emit(part);
                }
            }
        };
        let bytes = ident.as_bytes();
        let mut start = 0;
        for (i, &curr) in bytes.iter().enumerate() {
            if matches!(curr, b'_' | b'-' | b'.' | b':') {
                push(start, i);
                start = i + 1;
            } else if i > start {
                let prev = bytes[i - 1];
                if (prev.is_ascii_lowercase() && curr.is_ascii_uppercase())
                    || (prev.is_ascii_alphabetic() && curr.is_ascii_digit())
                    || (prev.is_ascii_digit() && curr.is_ascii_alphabetic())
                    || (prev.is_ascii_uppercase()
                        && curr.is_ascii_uppercase()
                        && bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase))
                {
                    push(start, i);
                    start = i;
                }
            }
        }
        push(start, bytes.len());
    }

    /// Indexing and query expansion consume the same ordered stream. Only
    /// query expansion needs an owned string per token.
    pub fn tokenize_units(&self, text: &str, include_oov_bigrams: bool) -> Vec<String> {
        let mut tokens = Vec::new();
        self.visit_units(text, include_oov_bigrams, &mut |_, word| {
            tokens.push(word.to_owned())
        });
        tokens
    }

    // Channel order is part of the FTS position and phrase matching contract.
    fn visit_units(&self, text: &str, bigrams: bool, emit: &mut dyn FnMut(usize, &str)) {
        if text.is_empty() {
            return;
        }
        if !text.is_ascii() && text.chars().any(is_cjk) {
            self.push_cjk(text, bigrams, &mut |w| emit(0, w));
        }

        let mut lower = String::new();
        for ident in ascii_idents(text) {
            lower.clear();
            lower.push_str(ident);
            lower.make_ascii_lowercase();
            Self::identifier(ident, &lower, &mut |part| {
                if !STOP_EN.contains(part) {
                    emit(1, part);
                }
            });
        }
        // Preserve Unicode digit runs and the original word boundaries.
        for m in NUM_TOKEN_RE.find_iter(text) {
            lower.clear();
            lower.push_str(m.as_str());
            lower.make_ascii_lowercase();
            emit(2, &lower);
        }
    }

    fn push_cjk(&self, text: &str, bigrams: bool, emit: &mut dyn FnMut(&str)) {
        // Only consecutive one-character CJK cuts form OOV bigrams. Count
        // every window towards the original cap, including filtered pairs.
        let mut previous = None;
        let mut windows = 0;
        let mut pair = String::new();
        for token in self.jieba().cjk_tokens(text, Mode::Search) {
            let word = token.word.trim();
            let mut chars = word.chars();
            let first = chars.next();
            if let Some(c) = first.filter(|&c| is_cjk(c) && chars.as_str().is_empty()) {
                if bigrams {
                    if let Some(prev) = previous.replace(c) {
                        if windows < 256
                            && !CJK_BIGRAM_STOP_CHARS.contains(prev)
                            && !CJK_BIGRAM_STOP_CHARS.contains(c)
                        {
                            pair.clear();
                            pair.push(prev);
                            pair.push(c);
                            emit(&pair);
                        }
                        windows += 1;
                    }
                }
                continue;
            }
            previous = None;
            windows = 0;
            if first.is_some_and(is_cjk) || chars.any(is_cjk) {
                if word.chars().all(is_cjk) {
                    emit(word);
                } else {
                    emit(&word.to_lowercase());
                }
            }
        }
    }

    /// Preserve term frequencies without allocating a Vec of owned tokens.
    pub fn tokenize_for_fts(&self, text: &str) -> String {
        // Log output often repeats lines. Reuse their tokens in-place, retaining
        // every occurrence and the global CJK, identifier and number ordering.
        let runs = repeated_lines(text);
        if !runs.is_empty() {
            let mut parts = [String::new(), String::new(), String::new()];
            for (part, count) in runs {
                let start = parts.each_ref().map(String::len);
                self.visit_units(part, true, &mut |i, word| {
                    parts[i].push_str(word);
                    parts[i].push(' ');
                });
                for (at, out) in start.into_iter().zip(&mut parts) {
                    let end = out.len();
                    if end > at && count > 1 {
                        out.reserve((end - at) * (count - 1));
                        for _ in 1..count {
                            out.extend_from_within(at..end);
                        }
                    }
                }
            }
            let [mut out, words, nums] = parts;
            out.reserve(words.len() + nums.len());
            out.push_str(&words);
            out.push_str(&nums);
            out.pop();
            return out;
        }
        let mut out = String::with_capacity(text.len());
        self.visit_units(text, true, &mut |_, word| {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        });
        out
    }

    /// High-precision topic/entity term extraction (preserves lowercase technical English!).
    pub fn extract_topic_terms(&self, text: &str) -> HashMap<String, usize> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        if text.is_empty() {
            return counts;
        }
        let cleaned = Self::strip_noise(text);
        if !cleaned.is_ascii() {
            for tag in self.jieba().cjk_tokens(&cleaned, Mode::Tags) {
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
        }
        for raw in ascii_idents(&cleaned) {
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
        let units = self.tokenize_units(&bounded, false);
        for tok in &units {
            if !GENERIC_CN.contains(tok.as_str())
                && !VERB_CN.contains(tok.as_str())
                && seen_primary.insert(tok.clone())
            {
                word_pool.push(tok.clone());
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
            for tok in &units {
                if seen_primary.insert(tok.clone()) {
                    word_pool.push(tok.clone());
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
        let with_bigrams = if bounded.is_ascii() {
            units
        } else {
            self.tokenize_units(&bounded, true)
        };
        for tok in with_bigrams {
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
                        || self.jieba().tokens(word, Mode::Standard).len() > 1)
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
                    || ascii_idents(&query.raw).any(|m| {
                        let token = m.trim_end_matches('.');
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

// Same leftmost, non-overlapping matches as [A-Za-z][A-Za-z0-9_.-]{1,40}.
// Both ends of every returned slice are ASCII boundaries, even in mixed text.
fn ascii_idents(text: &str) -> impl Iterator<Item = &str> {
    let bytes = text.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < bytes.len() {
            let start = i;
            let letter = bytes[i].is_ascii_alphabetic();
            i += 1;
            if !letter {
                continue;
            }
            while i < bytes.len()
                && i - start < 41
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-' | b'.'))
            {
                i += 1;
            }
            if i - start >= 2 {
                return Some(&text[start..i]);
            }
        }
        None
    })
}

/// A newline breaks all three token streams including OOV bigrams.
/// Leave non-repeating spans intact. Return no runs for the common case.
fn repeated_lines(text: &str) -> Vec<(&str, usize)> {
    let mut runs = Vec::new();
    if text.len() < 256 {
        return runs;
    }
    let mut start = 0;
    let mut pos = 0;
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let mut count = 1;
        if line.len() >= 6 {
            while lines.next_if_eq(&line).is_some() {
                count += 1;
            }
        }
        if count > 1 {
            if start < pos {
                runs.push((&text[start..pos], 1));
            }
            runs.push((line, count));
            start = pos + line.len() * count;
            // Leave any further text to the normal tokenizer in a single span.
            if runs.len() >= 128 {
                break;
            }
        }
        pos += line.len() * count;
    }
    if start > 0 && start < text.len() {
        runs.push((&text[start..], 1));
    }
    runs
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_scan_matches_the_original_pattern_at_byte_boundaries() {
        let pattern = Regex::new(r"[A-Za-z][A-Za-z0-9_\-\.]{1,40}").unwrap();
        for n in [0, 1, 2, 39, 40, 41, 42, 80, 81, 82, 83, 4096] {
            for ch in ["Z", "4", ".", "-", "_", "K", "𠀀"] {
                let input = format!("姓éa9𠀀b0.C\r\n9_A{}B_99.云B-C-z", ch.repeat(n));
                let expected: Vec<_> = pattern.find_iter(&input).map(|m| m.as_str()).collect();
                assert_eq!(ascii_idents(&input).collect::<Vec<_>>(), expected);
            }
        }
    }

    #[test]
    fn repeated_lines_keep_all_fts_positions_in_each_stream() {
        let t = Tokenizer::new(&["SQL用户".into(), "联调工具".into()], &[]);
        let lines = [
            "SQL用户测试 API_v2.4.52 ١٢٣４０ 0xFF 组合e\u{301}\r\n".to_owned(),
            "𠀀🌈联调工具 404 123_45 \t 未知术语\n".to_owned(),
            "        \r\n".to_owned(),
            format!("{}\n", "あ".repeat(300)),
        ];
        for line in lines {
            let mut text = format!("起点 123\n{}孤立行\n", line.repeat(32));
            for n in 0..140 {
                text.push_str(&format!("行 {n}\n重复行 {n}\n重复行 {n}\n"));
            }
            text.push_str("1234 末段 noNewline");
            let runs = repeated_lines(&text);
            assert!(runs.iter().any(|&(_, n)| n == 32));
            assert_eq!(
                runs.iter().map(|(s, n)| s.repeat(*n)).collect::<String>(),
                text
            );
            assert_eq!(
                t.tokenize_for_fts(&text),
                t.tokenize_units(&text, true).join(" ")
            );
        }
    }

    #[test]
    fn ascii_queries_defer_dictionary_without_losing_custom_words_or_aliases() {
        let word = "云杉归档器".to_string();
        let custom = Tokenizer::new(
            std::slice::from_ref(&word),
            &[vec!["rust".into(), "ferris".into()]],
        );
        let ordinary = Tokenizer::new(&[], &[]);
        let other = Tokenizer::new(&[], &[]);
        assert!(Arc::ptr_eq(&ordinary.synonym_map, &other.synonym_map));
        assert_eq!(custom.synonyms_of("RUST")[0], "ferris");
        assert!(!ordinary.synonyms_of("rust").contains(&"ferris".into()));
        let q = custom.expand_query("Rust HTTPServer_42 8080");
        assert!(q.primary_terms.iter().any(|w| w == "httpserver_42"));
        assert!(q.primary_terms.iter().any(|w| w == "8080"));
        assert!(custom.jieba.get().is_none());
        assert!(custom.tokenize_units(&word, true).contains(&word));
        assert!(custom.jieba.get().is_some());
    }

    #[test]
    fn fts_preserves_repetitions_boundaries_and_oov_window_limit() {
        let t = Tokenizer::new(&["SQL用户".into()], &[]);
        let text = "SQL用户，SQL用户 API_v12_API TestHTTP2Server a.a １２３ 0xABCD
"
        .repeat(40);
        let units = t.tokenize_units(&text, true);
        assert_eq!(t.tokenize_for_fts(&text), units.join(" "));
        for word in ["api_v12_api", "api", "１２３", "0xabcd"] {
            assert_eq!(units.iter().filter(|v| *v == word).count(), 40, "{word}");
        }
        let run = "あ".repeat(300);
        assert_eq!(t.tokenize_units(&run, true), vec!["ああ"; 256]);
        assert!(t.tokenize_units(&run, false).is_empty());
        assert_eq!(
            t.tokenize_units("あい ABC あい", true),
            ["あい", "あい", "abc"]
        );
        assert_eq!(t.tokenize_units("あ い", true), Vec::<String>::new());
    }

    #[test]
    fn mixed_identifiers_split_only_at_ascii_boundaries() {
        assert_eq!(
            Tokenizer::split_identifier("用户HTTPServer_42-API.api"),
            [
                "用户httpserver_42-api.api",
                "用户http",
                "server",
                "42",
                "api"
            ]
        );
        assert_eq!(Tokenizer::split_identifier("A💡B2"), ["a💡b2", "a💡b"]);
    }
}
