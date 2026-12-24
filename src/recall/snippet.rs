//! A search result has one message and one reference. When an answer gives
//! context first and a result much later, quote both from that same message.
use super::{decisions, match_position, SourceMatch};
use crate::extract::{DONE, PENDING, USER_CHANGE};
use crate::tokenizer::QueryConcept;
use crate::{db::SourceRecordRow, model::Role};
use regex::Regex;
use std::sync::LazyLock;

const MAX: usize = 240;
const LONG_BYTES: usize = 6000;

/// A pasted log may contain a correction about an entirely different topic.
/// Only a correction in the sentence containing the hit can displace the
/// original instruction. Prefer a focused request over a lengthy repetition.
pub(super) fn prompt_priority(text: &str, byte: usize) -> (bool, bool) {
    let direct = text.chars().nth(MAX).is_none();
    let correction = USER_CHANGE.is_match(text)
        && crate::extract::sentence_spans(text)
            .iter()
            .any(|(start, sentence)| {
                (*start..*start + sentence.len()).contains(&byte)
                    && !sentence.ends_with(['?', '？'])
                    && USER_CHANGE.is_match(sentence)
            });
    (correction, direct)
}

/// Prefer a quote within a longer request. A complete question by itself
/// should still use the answer, artifact and correction selection below.
pub(super) fn literal_prompt<'a>(rec: &'a SourceRecordRow, query: &str) -> Option<SourceMatch<'a>> {
    rec.prompts.iter().enumerate().find_map(|(index, text)| {
        let folded = text.to_lowercase();
        let byte = folded.find(query)?;
        if folded.trim_end_matches(['。', '？', '?', '.', ' ']) == query {
            return None;
        }
        Some(SourceMatch {
            role: "prompt",
            index,
            start: match_position(text, &folded, byte),
            length: query.chars().count(),
            text,
        })
    })
}

// Short changes are often reported in the next user turn, with only a
// setting name and its new value. Never bridge an intervening task.
pub(super) fn corrected_value<'a>(
    rec: &'a SourceRecordRow,
    hit: &SourceMatch<'a>,
    query: &str,
    terms: &[String],
) -> Option<SourceMatch<'a>> {
    let topic = change_topic(query)?;
    let i = rec
        .timeline
        .iter()
        .position(|t| t.label() == hit.role && t.index == hit.index)?;
    let previous = rec.timeline[..=i]
        .iter()
        .rev()
        .find(|t| t.role == Role::Prompt)?;
    let links = decisions::corrections(rec);
    let root = links
        .get(&previous.index)
        .map_or(previous.index, |link| link.request);
    let prior = rec.prompts.get(root)?;
    let folded = prior.to_lowercase();
    if !terms.iter().any(|word| {
        !["调整", "改为", "改成", "改到", "多少", "最后"].contains(&word.as_str())
            && folded.contains(word)
    }) {
        return None;
    }
    let (&index, _) = links
        .iter()
        .rev()
        .find(|(_, link)| link.request == root && link.applies(topic, prior))?;
    let text = rec.prompts.get(index)?;
    let start = text
        .chars()
        .position(|c| c.is_ascii_digit())
        .or_else(|| query.contains("什么").then_some(0))?;
    Some(SourceMatch {
        role: "prompt",
        index,
        start,
        length: 1,
        text,
    })
}
static CHECKS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)验证|验收|检查|测试|通过|回归|结果|\b(?:test(?:ed|s)?|verify|verified|checks?|results?)\b").unwrap()
});
static CHOICE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)最终决定|决定采用|最终(?:选择|采用|定为|改成|改为)|统一使用|决定使用|结论[：:]|最后采用|\b(?:decided to|settled on|we chose|decision:)").unwrap()
});
static REASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)原因|根因|因为|为什么|导致|因此|\b(?:why|because|root cause)\b").unwrap()
});

fn answer(query: &str, text: &str) -> Option<usize> {
    let last = |re: &Regex| re.find_iter(text).last().map(|m| m.start());
    let check = || {
        last(&decisions::VERIFIED)
            .max(last(&decisions::UNRESOLVED))
            .max(last(&PENDING))
    };
    if CHECKS.is_match(query) {
        if let Some(p) = check() {
            return Some(p);
        }
    }
    if REASON.is_match(query) {
        if let Some(p) = last(&REASON) {
            return Some(p);
        }
    }
    last(&CHOICE)
        .or_else(|| last(&USER_CHANGE))
        .or_else(check)
        .or_else(|| last(&DONE))
}

// Look for two or more distinct query terms close together outside the
// primary window. Overlapping tokenizations of one word count only once.
fn supporting_cluster(text: &str, primary: &[String], at: usize) -> Option<usize> {
    if primary.len() < 2 {
        return None;
    }
    let folded = text.to_lowercase();
    let mut spans = Vec::new();
    for (i, word) in primary.iter().enumerate().take(32) {
        for (byte, _) in folded.match_indices(word).take(12) {
            spans.push((byte, std::cmp::Reverse(word.len()), i));
        }
    }
    spans.sort_unstable();
    let mut best = None;
    for (j, &(start, _, _)) in spans.iter().enumerate() {
        let mut seen = 0u32;
        let mut end = start;
        let mut weight = 0;
        for &(pos, std::cmp::Reverse(width), id) in &spans[j..] {
            if pos - start > 90 {
                break;
            }
            if pos < end || seen & (1 << id) != 0 {
                continue;
            }
            end = pos + width;
            weight += width;
            seen |= 1 << id;
        }
        if seen.count_ones() < 2 {
            continue;
        }
        let pos = match_position(text, &folded, start);
        if pos.abs_diff(at) < 100 {
            continue;
        }
        let key = (
            seen.count_ones(),
            weight,
            std::cmp::Reverse(end - start),
            pos,
        );
        best = Some(best.map_or(key, |prev| key.max(prev)));
    }
    best.map(|(_, _, _, pos)| pos)
}

impl SourceMatch<'_> {
    /// On long answers the longest term often first occurs in an introduction.
    /// Keep that same term, but prefer an occurrence close to more concepts.
    /// Only the returned page pays for this pass; ties keep the first position.
    pub(super) fn focus_long_answer(&mut self, query: &str, groups: &[QueryConcept]) {
        if self.role != "assistant"
            || self.text.len() <= LONG_BYTES
            || groups.len() < 2
            || !super::artifacts::requested(query).is_empty()
        {
            return;
        }
        let anchor = self.value().to_lowercase();
        if anchor.is_empty() || anchor == query {
            return;
        }
        let folded = self.text.to_lowercase();
        let mut best = (0, 0);
        for (byte, _) in folded.match_indices(&anchor).take(16) {
            let lo = folded[..byte]
                .char_indices()
                .rev()
                .nth(47)
                .map_or(0, |(i, _)| i);
            let end = byte + anchor.len();
            let hi = folded[end..]
                .char_indices()
                .nth(96)
                .map_or(folded.len(), |(i, _)| end + i);
            let window = &folded[lo..hi];
            let score = groups.iter().filter(|g| g.matches(window)).count();
            if score > best.0 {
                best = (score, byte);
            }
            if score == groups.len() {
                break;
            }
        }
        if best.0 >= 2 && best.1 > 0 {
            self.start = match_position(self.text, &folded, best.1);
        }
    }

    pub(super) fn snippet(&self, query: &str, primary: &[String]) -> String {
        // Keep search bounded for giant logs. Do not scan unrelated sections
        // of a large document for a generic completion statement.
        if self.text.len() > LONG_BYTES {
            return self.excerpt(MAX);
        }
        // Keep the original reference in message coordinates, even when a
        // multi-task answer needs a narrower window for snippet selection.
        if self.text.contains('\n') {
            let mut first = 0;
            let mut last = self.text.len();
            let mut offset = 0;
            let hit = self
                .text
                .char_indices()
                .nth(self.start)
                .map_or(last, |(i, _)| i);
            for line in self.text.split_inclusive('\n') {
                if decisions::new_task(line.trim_start()) {
                    if offset > hit {
                        last = offset;
                        break;
                    }
                    first = offset;
                }
                offset += line.len();
            }
            if first > 0 || last < self.text.len() {
                let local = SourceMatch {
                    start: self.start - self.text[..first].chars().count(),
                    text: &self.text[first..last],
                    ..*self
                };
                return local.windowed_snippet(query, primary);
            }
        }
        self.windowed_snippet(query, primary)
    }

    fn windowed_snippet(&self, query: &str, primary: &[String]) -> String {
        let n = self.text.chars().count();
        if n <= MAX {
            return self.text.to_owned();
        }
        let mid = self.start;
        let mut start = mid
            .saturating_sub(MAX.saturating_sub(self.length) / 3)
            .min(n - MAX);
        let window =
            |lo: usize, size: usize| self.text.chars().skip(lo).take(size).collect::<String>();
        let span = |lo: usize| {
            format!(
                "{}{}{}",
                if lo > 0 { "…" } else { "" },
                window(lo, MAX),
                if lo + MAX < n { "…" } else { "" }
            )
        };
        if self.role != "assistant"
            || self.length > 100
            || self.text.starts_with("[external_agent_tool_")
        {
            return span(start);
        }
        let cue = answer(query, self.text).map(|byte| self.text[..byte].chars().count());
        let support = supporting_cluster(self.text, primary, mid);
        let Some(at) = support.or(cue) else {
            return span(start);
        };
        let left = mid.min(at.saturating_sub(22));
        let right = (mid + self.length).max((at + 64).min(n));
        if right - left <= MAX {
            start = start.clamp(right.saturating_sub(MAX), left);
            return span(start);
        }
        // Keep the original match intact and mark gaps explicitly.
        let primary = mid.saturating_sub((134 - self.length) / 3).min(n - 134);
        let secondary = at.saturating_sub(32).min(n - 103);
        let ((a, alen), (b, blen)) = if secondary < primary {
            ((secondary, 103), (primary, 134))
        } else {
            ((primary, 134), (secondary, 103))
        };
        if a + alen >= b {
            return span(start);
        }
        format!(
            "{}{} … {}{}",
            if a > 0 { "…" } else { "" },
            window(a, alen),
            window(b, blen),
            if b + blen < n { "…" } else { "" }
        )
    }
}

// Normalize the field even if the question doesn't name a speaker. In that
// case keep the ordinary answer ranking if no correction can be found.
fn change_topic(query: &str) -> Option<&str> {
    static CHANGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:我后来把|我上次把)?(.+?)(?:最后|后来)?(?:改成|改为|改到|调整为|调整到|调整成)了?(?:多少|什么)[？?。]?$").unwrap()
    });
    let topic = CHANGE.captures(query.trim())?.get(1)?.as_str().trim();
    (topic.chars().count() >= 2).then_some(topic)
}

/// Recognize first/second person questions only when a subject remains.
/// A quoted sentence containing "我" or "你" alone carries no speaker intent.
pub(super) fn speaker_query(query: &str) -> Option<(Role, &str)> {
    let q = query.trim().trim_end_matches(['？', '?', '。']);
    if q.starts_with("我后来把") || q.starts_with("我上次把") {
        if let Some(topic) = change_topic(q) {
            return Some((Role::Prompt, topic));
        }
    }
    for (role, markers) in [
        (
            Role::Prompt,
            &[
                "我之前要求",
                "我当时要求",
                "我之前说过",
                "我当时说",
                "我上次说",
                "我当时纠正",
                "我上次纠正",
                "我的原话",
                "我之前对",
                "我当时对",
            ][..],
        ),
        (
            Role::Assistant,
            &[
                "你当时是如何处理",
                "你上次是如何处理",
                "你当时是如何解决",
                "你上次是如何解决",
                "你上次是怎么解决",
                "你上次怎么解决",
                "你当时是怎么解决",
                "你当时怎么解决",
                "你之前怎么解决",
                "你上次怎么回答",
                "你上次说",
                "你当时说",
                "你之前说过",
                "你上次的回复",
                "你当时的答复",
            ][..],
        ),
    ] {
        for marker in markers {
            if let Some(rest) = q.strip_prefix(marker) {
                let mut topic =
                    rest.trim_matches(|c: char| c.is_whitespace() || "：:，,“”「」".contains(c));
                for suffix in [
                    "有什么要求",
                    "有哪些要求",
                    "说了什么",
                    "是怎么做的",
                    "的问题",
                    "了什么",
                    "什么",
                    "的",
                ] {
                    if let Some(t) = topic.strip_suffix(suffix) {
                        topic = t.trim();
                        break;
                    }
                }
                if topic.chars().count() >= 2 {
                    return Some((role, topic));
                }
            }
        }
    }
    // Keep the requested kind of evidence in the query. Stripping "验证结果"
    // would give an unrelated final reply the same weight as a test report.
    if q.ends_with("上次测试结果怎么样") || q.ends_with("上次验证结果怎么样") {
        return Some((Role::Assistant, query));
    }
    for (role, suffix) in [
        (Role::Prompt, "我当时怎么说的"),
        (Role::Prompt, "我之前有什么要求"),
        (Role::Prompt, "我后来怎么纠正的"),
        (Role::Assistant, "你上次是怎么解决的"),
        (Role::Assistant, "你当时怎么回答的"),
    ] {
        if let Some(topic) = q.strip_suffix(suffix) {
            let topic = topic.trim_end_matches(|c: char| c.is_whitespace() || "，,：:".contains(c));
            if topic.chars().count() >= 2 {
                return Some((role, topic));
            }
        }
    }
    None
}
