//! Locate the requested artifact in archived messages, including the middle of
//! long sessions omitted from the short artifact list stored in the index.
use super::SourceMatch;
use crate::db::SourceRecordRow;
use crate::extract::{
    COMMIT_RE, PATH_NIX_RE, PATH_WIN_RE, QUOTED_PATH_RE, REL_CODE_PATH_RE, VER_NOISE_PREFIXES,
    VER_RE,
};
use crate::model::{Phase, Role, Turn};
use crate::tokenizer::question_filler;
use regex::{Match, Regex, RegexSet};
use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::LazyLock;

const KINDS: [&str; 3] = ["commit", "path", "version"];
static INTENTS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)哈希|提交(?:号|编号|记录|历史|id|sha|是)|(?:哪次|哪个|上次|最近|最终|最后)提交|(?:^|\s)提交(?:$|\s)|(?-u:\b(?:commits?|hash(?:es)?|sha(?:-?1)?|revision)\b)",
        r"路径|文件|目录|(?i-u:\b(?:paths?|files?|filenames?|filepaths?|folders?|directory|directories)\b)",
        r"版本|(?i-u:\bversions?\b)",
    ]).unwrap()
});

pub(super) fn requested(query: &str) -> Vec<&'static str> {
    INTENTS.matches(query).iter().map(|i| KINDS[i]).collect()
}

// Additional *read-only* forms used in release notes and Chinese replies.
// Keep the index extractors and their quotas unchanged.
static LABELED_SHA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:提交\s*(?:id|编号|sha)|哈希(?:值)?|commit\s+(?:id|hash|sha)|(?-u:\bhash))\s*(?:[:：#]|为|是|is|was)?\s*[`*]*([a-f0-9]{7,40})(?-u:\b)").unwrap()
});
static LABELED_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:版本号?|发布(?:了|到)?|升级到|(?-u:\b(?:version|release)))\s*(?:[:：#]|为|是|is|was)?\s*[`*]*(v?[0-9]+\.[0-9]+(?:\.[0-9]+)?)(?-u:\b)").unwrap()
});
static MARKED_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:\*\*|`)(v?[0-9]+\.[0-9]+(?:\.[0-9]+)?)(?:\*\*|`)").unwrap());
static CODE_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:^|[\s(`'":：=])((?:[.~]?/)?(?:[A-Za-z0-9_.@+-]+/){0,24}[A-Za-z0-9_.@+-]+\.(?:swift|m|mm|hpp|rs|py|tsx?|jsx?|go|java|kt|cpp|c|h|md|toml|json|ya?ml|sql|sh))(?-u:\b)"#).unwrap()
});

fn spans<'a>(text: &'a str, kinds: &[&str]) -> Vec<(&'static str, Match<'a>)> {
    let mut spans = Vec::new();
    let mut capture = |kind: &'static str, re: &Regex, group| {
        spans.extend(
            re.captures_iter(text)
                .filter_map(|m| m.get(group).map(|v| (kind, v))),
        );
    };
    if kinds.contains(&"commit") {
        capture("commit", &COMMIT_RE, 1);
        capture("commit", &LABELED_SHA, 1);
    }
    if kinds.contains(&"version") {
        capture("version", &LABELED_VERSION, 1);
        capture("version", &MARKED_VERSION, 1);
        capture("version", &VER_RE, 1);
    }
    if kinds.contains(&"path") {
        capture("path", &QUOTED_PATH_RE, 1);
        capture("path", &PATH_NIX_RE, 2);
        capture("path", &REL_CODE_PATH_RE, 1);
        capture("path", &CODE_FILE, 1);
        spans.extend(
            PATH_WIN_RE
                .find_iter(text)
                .filter(|m| m.len() > 8)
                .map(|v| ("path", v)),
        );
    }
    // Keep a quoted path with spaces intact, excluding shorter captures of its parts.
    spans.sort_unstable_by_key(|(kind, m)| (*kind, m.start(), Reverse(m.end())));
    spans
}

fn artifact_value<'a>(kind: &str, text: &str, m: Match<'a>) -> Option<&'a str> {
    let value = m
        .as_str()
        .trim_end_matches(|c: char| ".,;:）)`'\"".contains(c));
    if value.contains("***") || value.contains("[REDACTED") {
        return None;
    }
    if kind == "version" {
        let first = value.split_whitespace().next()?.to_ascii_lowercase();
        if VER_NOISE_PREFIXES.contains(first.as_str())
            || text[m.end()..]
                .strip_prefix('.')
                .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit()))
        {
            return None;
        }
    }
    (3..=240).contains(&value.len()).then_some(value)
}

// The same generic nouns occur in most release notes and should not vote
// for a particular topic. Keep the original search terms for ordinary recall.
fn topic_terms(terms: &[String]) -> Vec<String> {
    static GENERIC: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
        "提交 修改 更新 最终 发布 发布了 部署 上线 编号 记录 具体 对应 名称 最新
         release deploy deployment what where which the was is latest last number id
         please show me we did change changed updated were are when for of git to my our on and"
            .split_ascii_whitespace()
            .collect()
    });
    terms
        .iter()
        .map(|t| {
            t.trim_matches(|c: char| "，。？！?,.!".contains(c))
                .to_lowercase()
        })
        .filter(|t| {
            t.chars().count() >= 2
                && !question_filler(t)
                && !INTENTS.is_match(t)
                && !GENERIC.contains(t.as_str())
        })
        .collect()
}

// A short action-only follow-up can refer to the preceding topic. Require
// the whole action to fit. A trailing file exclusion does not change the topic.
pub(super) fn commit_followup(text: &str) -> bool {
    static ACTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?ix)^(?:
            [\s,.!，。！、；;：:] | 提交 | 推送 | 代码 | 改动 | 修改 | 变更 | 暂存 | 工作区 |
            本地 | 当前 | 这次 | 本次 | 这些 | 刚才 | 所有 | 全部 | 直接 | 现在 | 可以 | 没问题 |
            确认 | 相关 | 内容 | 信息 | 消息 | 日志 | 说明 | 描述 | 中文 | 英文 | 简要 | 简洁 |
            一下 | 一起 | 一并 | 进行 | 然后 | 并且 | 使用 | [好行嗯那就请帮我你把将的了吧并且再给用写和都下到] |
            (?-u:\b(?:git|commit|push|please|then|and|the|these|this|it|code|changes|now|ok|all|message|in|chinese|english)\b)
        )+(?:[,，]\s*(?:忽略|排除|跳过|不包含|不含|except\b|excluding\b)[^,，。！？!?；;\n]+(?:文件|目录|files?|folders?)[.。]?)?$").unwrap()
    });
    text.chars().take(33).count() <= 32
        && (text.contains("提交") || text.to_ascii_lowercase().contains("commit"))
        && ACTION.is_match(text)
}

pub(super) fn locate<'a>(
    rec: &'a SourceRecordRow,
    kinds: &[&str],
    terms: &[String],
    limit: usize,
) -> Vec<(&'static str, SourceMatch<'a>)> {
    if limit == 0 || kinds.is_empty() {
        return Vec::new();
    }
    let topics = topic_terms(terms);
    let relevance = |s: &str| {
        if topics.is_empty() {
            return 0;
        }
        let folded = s.to_lowercase();
        topics
            .iter()
            .filter(|t| folded.contains(*t))
            .map(|t| t.chars().count())
            .sum::<usize>()
    };
    struct Candidate<'a> {
        score: (usize, u8, Option<usize>, usize),
        kind: &'static str,
        value: &'a str,
        turn: Turn,
        text: &'a str,
        byte: usize,
    }
    let mut ranked: Vec<Candidate> = Vec::new();
    let mut prompt = 0;
    let mut followup = 0;
    let mut scan = |turn: Turn, position: Option<usize>| {
        let prior = prompt;
        let text = match turn.role {
            Role::Prompt => {
                prompt = 0;
                followup = 0;
                rec.prompts.get(turn.index)
            }
            Role::Assistant => rec.asst.get(turn.index),
        };
        let Some(text) = text.map(String::as_str) else {
            return;
        };
        let matches = spans(text, kinds);
        if matches.is_empty() && turn.role != Role::Prompt {
            return;
        }
        let direct = relevance(text);
        if turn.role == Role::Prompt && position.is_some() {
            prompt = direct;
            // Only a direct match may be carried forward, and only once.
            if direct == 0 && prior > 0 && kinds.contains(&"commit") && commit_followup(text) {
                followup = prior;
            }
        }
        let phase = match (turn.role, turn.phase) {
            (Role::Assistant, _) if text.starts_with("[external_agent_tool_") => 0,
            (_, Phase::Commentary) => 0,
            (Role::Prompt, _) => 1,
            (_, Phase::FinalAnswer) => 3,
            _ => 2,
        };
        let mut previous = ("", 0);
        for (kind, m) in matches {
            if previous.0 == kind && m.start() < previous.1 {
                continue;
            }
            previous = (kind, m.end());
            let Some(value) = artifact_value(kind, text, m) else {
                continue;
            };
            // Prefer a nearby mention when several paths occur in one long answer.
            let local = if direct > 0 && text.len() > 400 {
                let lo = text[..m.start()]
                    .char_indices()
                    .rev()
                    .nth(90)
                    .map_or(0, |(i, _)| i);
                let hi = text[m.end()..]
                    .char_indices()
                    .nth(90)
                    .map_or(text.len(), |(i, _)| m.end() + i);
                relevance(&text[lo..hi])
            } else {
                direct
            };
            let linked = if kind == "commit" {
                prompt.max(followup)
            } else {
                prompt
            };
            // Release notes often name several products. Prefer the product
            // next to the version, including a value in Markdown emphasis.
            let label = if kind == "version" {
                let lo = text[..m.start()]
                    .char_indices()
                    .rev()
                    .take(30)
                    .take_while(|(_, c)| !".,，。；;!！\n".contains(*c))
                    .last()
                    .map_or(m.start(), |(i, _)| i);
                relevance(&text[lo..m.end()])
            } else {
                0
            };
            let score = (
                linked.max(local).max(direct.min(1)) + label,
                phase,
                position,
                local,
            );
            if score.0 == 0 && !topics.is_empty() {
                continue;
            }
            // Keep only the best occurrence of each value and at most limit
            // candidates across messages, even in a very long build log.
            if let Some(i) = ranked.iter().position(|r| r.value == value) {
                if ranked[i].score >= score {
                    continue;
                }
                ranked.remove(i);
            }
            let i = ranked.partition_point(|r| r.score >= score);
            if i < limit {
                ranked.insert(
                    i,
                    Candidate {
                        score,
                        kind,
                        value,
                        turn,
                        text,
                        byte: m.start(),
                    },
                );
                ranked.truncate(limit);
            }
        }
    };
    if rec.timeline.is_empty() {
        // Role arrays alone cannot associate a reply with a prompt or date it.
        for i in 0..rec.prompts.len() {
            scan(Turn::prompt(i, None), None);
        }
        for i in 0..rec.asst.len() {
            scan(Turn::assistant(i, None), None);
        }
    } else {
        for (i, &turn) in rec.timeline.iter().enumerate() {
            scan(turn, Some(i));
        }
    }
    ranked
        .into_iter()
        .map(|r| {
            (
                r.kind,
                SourceMatch {
                    role: r.turn.label(),
                    index: r.turn.index,
                    start: r.text[..r.byte].chars().count(),
                    length: r.value.chars().count(),
                    text: r.text,
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::Tokenizer;

    fn record() -> SourceRecordRow {
        SourceRecordRow {
            source_path: String::new(),
            canonical_id: String::new(),
            native_id: String::new(),
            agent: String::new(),
            source_priority: 1,
            msgs: 0,
            raw_chars: 0,
            title: String::new(),
            title_src: String::new(),
            cwd: String::new(),
            start: 0.,
            end: 0.,
            prompts: vec!["请完成 BrightRelay 的修复".into(), "另一个项目".into()],
            asst: vec![
                "BrightRelay 提交 1234567".into(),
                "✅ 先前提交 1234567".into(),
                "完成 🎯，提交 ID `7654abc` ，文件 `src/Bridge.swift`，版本号：1.2.3".into(),
                "提交 9999999，文件 src/other.rs，版本 v8.9.0".into(),
            ],
            timeline: vec![
                Turn::prompt(0, None),
                Turn::assistant(0, None).with_phase(Some("commentary")),
                Turn::assistant(1, None).with_phase(Some("final_answer")),
                Turn::assistant(2, None).with_phase(Some("final_answer")),
                Turn::prompt(1, None),
                Turn::assistant(3, None).with_phase(Some("final_answer")),
            ],
            truncated_messages: 0,
            unsupported_messages: 0,
        }
    }

    #[test]
    fn intent_and_coordinates_use_actual_archived_message() {
        assert!(requested("commitment filepathology inversion 提交表单").is_empty());
        assert_eq!(requested("Git SHA, source files and version"), KINDS);
        let rec = record();
        let tokenizer = Tokenizer::new(&[], &[]);
        for (query, value) in [
            ("BrightRelay 的提交哈希是什么？", "7654abc"),
            ("BrightRelay 修改了哪个文件？", "src/Bridge.swift"),
            ("BrightRelay 发布了哪个版本？", "1.2.3"),
        ] {
            let q = tokenizer.expand_query(query);
            let terms = super::super::collect_search_terms(
                &q.raw.to_lowercase(),
                &q.primary_terms,
                &q.synonym_terms,
            );
            let hits = locate(&rec, &requested(query), &terms, 1);
            assert_eq!(hits.len(), 1, "{query}");
            let hit = &hits[0].1;
            assert_eq!((hit.role, hit.index), ("assistant", 2), "{query}");
            let prefix = hit.text.split_once(value).unwrap().0;
            assert_eq!(hit.start, prefix.chars().count());
            assert_eq!(hit.length, value.chars().count());
        }
    }

    #[test]
    fn unordered_roles_never_inherit_prompt_relevance_or_duplicate_paths() {
        let mut rec = record();
        rec.timeline.clear();
        let terms = ["brightrelay".into()];
        assert!(locate(&rec, &["path"], &terms, 3).is_empty());
        rec.asst =
            vec!["`/Users/a/Application Support/config.json` and `/Users/a/secret=***`".into()];
        let hits = locate(&rec, &["path"], &[], 8);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].1.length,
            "/Users/a/Application Support/config.json".len()
        );
    }

    #[test]
    fn only_an_action_only_prompt_can_carry_a_topic_forward_by_one_turn() {
        let mut rec = record();
        let terms = ["brightrelay".into(), "提交".into()];
        rec.timeline = vec![
            Turn::prompt(0, None),
            Turn::prompt(1, None),
            Turn::assistant(0, None),
        ];
        rec.asst = vec!["commit f00ba12, src/other.rs, v1.2.3".into()];
        for action in [
            "好的，提交一下代码，提交信息用中文。",
            "please commit these changes",
            "提交，忽略 demo 相关的文件",
            "commit, excluding debug files",
        ] {
            rec.prompts[1] = action.into();
            let hits = locate(&rec, &KINDS, &terms, 3);
            assert_eq!(hits.len(), 1, "{action}");
            assert_eq!(hits[0].0, "commit");
        }
        for other in [
            "另外一件事",
            "提交 NightClock",
            "提交，忽略缓存，改为提交 NightClock 文件",
            "提交订单页面",
            "commit src/other.rs",
        ] {
            rec.prompts[1] = other.into();
            assert!(locate(&rec, &KINDS, &terms, 3).is_empty(), "{other}");
        }
        rec.prompts[1] = "提交".into();
        rec.prompts.push("commit".into());
        rec.timeline.insert(2, Turn::prompt(2, None));
        assert!(locate(&rec, &KINDS, &terms, 3).is_empty());
        assert!(locate(&rec, &["commit"], &terms, 0).is_empty());
    }

    #[test]
    fn a_nearby_product_beats_a_different_version_in_a_more_recent_reply() {
        let mut rec = record();
        rec.asst[2] = "BrightRelay **2.4.6** 已安装。".into();
        rec.asst[3] = "NightClock 8.0 已安装，BrightRelay 未变动。".into();
        let hits = locate(&rec, &["version"], &["brightrelay".into()], 1);
        assert_eq!(hits[0].1.value(), "2.4.6");
    }

    #[test]
    fn artifact_only_questions_can_retrieve_the_latest_final_answer() {
        let rec = record();
        let tokenizer = Tokenizer::new(&[], &[]);
        for query in [
            "提交号是什么？",
            "修改了哪个文件？",
            "发布了哪个版本？",
            "which file did we change?",
            "what was the latest version?",
        ] {
            let q = tokenizer.expand_query(query);
            let terms = super::super::collect_search_terms(
                &q.raw.to_lowercase(),
                &q.primary_terms,
                &q.synonym_terms,
            );
            let hits = locate(&rec, &requested(query), &terms, 1);
            assert_eq!(
                hits.first().map(|(_, hit)| hit.index),
                Some(3),
                "{query} {terms:?}"
            );
        }
    }
}
