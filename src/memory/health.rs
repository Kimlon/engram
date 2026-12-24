//! A read-only review of the same resolved snapshot as `memory list`.
//! Grouping only supplies leads for a human. It never changes record status.
use super::{Kind, Record, Source, Status};
use regex::Regex;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::LazyLock;

#[derive(Serialize)]
pub struct Report<'a> {
    reviewed: usize,
    active: usize,
    findings: Vec<Finding<'a>>,
}

#[derive(Serialize)]
struct Finding<'a> {
    issue: &'static str,
    cwd: &'a str,
    records: Vec<Subject<'a>>,
    advice: &'static str,
}

#[derive(Serialize)]
struct Subject<'a> {
    id: &'a str,
    key: &'a str,
    kind: Kind,
    status: Status,
    source: Option<&'a Source>,
}

impl<'a> Report<'a> {
    fn flag(&mut self, issue: &'static str, group: &[&'a Record], advice: &'static str) {
        self.findings.push(Finding {
            issue,
            cwd: &group[0].cwd,
            records: group
                .iter()
                .map(|r| Subject {
                    id: &r.id,
                    key: &r.key,
                    kind: r.kind,
                    status: r.status,
                    source: r.source.as_ref(),
                })
                .collect(),
            advice,
        });
    }
}

fn temporary(text: &str) -> bool {
    static CUE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)本次|这次|这轮|本轮|这一次|暂时|暂且|仅今天|仅限当天|\b(?:this time|for now|today only|temporarily)\b").unwrap()
    });
    CUE.is_match(text)
}

// Keep numbers, identifiers, paths, case and negations intact. Use literal
// comparisons on multiline and quoted examples, not a similarity threshold.
fn comparison(text: &str) -> String {
    if text.contains(['\n', '\r', '`', '"', '“', '”']) || text.chars().take(361).count() > 360 {
        return text.to_owned();
    }
    let s = text.trim_end_matches(['。', '！', '!']).trim_end();
    // A lone English full stop is punctuation in prose. Preserve paths,
    // filenames, versions and ellipses where a trailing dot may be literal.
    let s = s
        .strip_suffix('.')
        .filter(|body| {
            body.split_whitespace().last().is_some_and(|word| {
                word.chars().any(char::is_alphabetic)
                    && word.chars().all(|c| c.is_alphanumeric() || c == '-')
            })
        })
        .unwrap_or(s);
    let plain = s
        .strip_prefix('请')
        .filter(|s| !s.starts_with(['求', '假']))
        .or_else(|| s.strip_prefix("Please "))
        .unwrap_or(s);
    if plain.chars().count() < 4 {
        return text.to_owned();
    }
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

// Only fold the predicate. Subjects, values, and all other words must still
// match literally, and the similarity check keeps its own case-sensitive key.
fn predicate(s: &str) -> Option<(&str, String, &str)> {
    static SKIP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)[\r\n？?。；;`“”"'「」]|--|不|无须|无需|别|如果|例如|比如|假设|\b(?:if|not|never|example|unless)\b"#).unwrap()
    });
    static VERB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"开启|关闭|启用|禁用|允许|禁止|\b(?i-u:enable|disable|allow|forbid)\b").unwrap()
    });
    if s.chars().take(361).count() > 360 || SKIP.is_match(s) || temporary(s) {
        return None;
    }
    let mut verbs = VERB.find_iter(s);
    let verb = verbs.next()?;
    if verbs.next().is_some() || s.len() == verb.len() {
        return None;
    }
    let before = &s[..verb.start()];
    let mut after = &s[verb.end()..];
    if verb.as_str().is_ascii() {
        // Word boundaries alone would treat path segments and method names as verbs.
        if before.ends_with(['/', '\\', '.', '-']) || after.starts_with(['/', '\\', '.', '-', '('])
        {
            return None;
        }
        // Strip a final period after a standalone number, but never after
        // a path, a dotted version, or an ellipsis.
        after = after
            .strip_suffix('.')
            .filter(|body| {
                body.split_whitespace()
                    .last()
                    .is_some_and(|word| word.bytes().all(|b| b.is_ascii_digit()))
            })
            .unwrap_or(after);
    }
    Some((before, verb.as_str().to_ascii_lowercase(), after))
}

/// Pass the result of `list` so all checks reflect the current project.
/// Ordered groups avoid pairwise scans or pairs of repeated findings.
pub fn health(records: &[Record]) -> Report<'_> {
    let mut report = Report {
        reviewed: records.len(),
        active: 0,
        findings: Vec::new(),
    };
    let mut conflicts = BTreeMap::<_, Vec<_>>::new();
    let mut exact = BTreeMap::<_, Vec<_>>::new();
    let mut phrases = BTreeMap::<_, Vec<_>>::new();
    for r in records {
        let cwd = r.cwd.as_str();
        match r.status {
            Status::Expired => {
                report.flag("expired", &[r], "期限已过。仍适用时请复核原文并更新期限。")
            }
            Status::Pending => report.flag(
                "pending",
                &[r],
                "来源或本地条件尚未核实。请检查引用、目录与核实条件。",
            ),
            Status::Conflict => conflicts
                .entry((cwd, r.key.to_ascii_lowercase()))
                .or_default()
                .push(r),
            Status::Active => {
                report.active += 1;
                if let Some(hint) = r.review_hint() {
                    report.flag("review", &[r], hint);
                }
                if r.expires.is_none() && temporary(&r.text) {
                    report.flag(
                        "temporary",
                        &[r],
                        "含临时措辞且未设期限。请核对是否为长期约定，或补充期限。",
                    );
                }
                exact.entry((cwd, r.text.as_str())).or_default().push(r);
                phrases
                    .entry((cwd, comparison(&r.text)))
                    .or_default()
                    .push(r);
            }
            Status::Superseded | Status::Revoked | Status::Forgotten => {}
        }
    }
    for group in conflicts.values() {
        report.flag(
            "conflict",
            group,
            "同一项目的同一键存在多个值。请核对来源后确认应保留的记录。",
        );
    }
    for group in exact.values().filter(|g| g.len() > 1) {
        report.flag(
            "duplicate",
            group,
            "不同键的正文相同。合并前请核对类别、来源、期限与生效条件。",
        );
    }
    let mut predicates = BTreeMap::<_, Vec<&Record>>::new();
    for ((cwd, s), group) in &phrases {
        if group.iter().any(|r| r.text != group[0].text) {
            report.flag(
                "similar",
                group,
                "仅礼貌前缀、空白或句尾标点有差异。请核对原文与各自的生效条件。",
            );
        }
        if let Some((before, verb, after)) = predicate(s) {
            predicates
                .entry((*cwd, before, verb, after))
                .or_default()
                .extend(group);
        }
    }
    for ((cwd, before, verb, after), group) in &predicates {
        let choices: &[&str] = match verb.as_str() {
            "关闭" | "禁用" => &["开启", "启用"],
            "禁止" => &["允许"],
            "disable" => &["enable"],
            "forbid" => &["allow"],
            _ => continue,
        };
        for other in choices
            .iter()
            .filter_map(|&positive| predicates.get(&(*cwd, *before, positive.to_owned(), *after)))
        {
            let both = [group.as_slice(), other.as_slice()].concat();
            report.flag(
                "possible_opposite",
                &both,
                "相同上下文出现相反动词。请核对适用条件和来源后再判断是否冲突。",
            );
        }
    }
    report
}
