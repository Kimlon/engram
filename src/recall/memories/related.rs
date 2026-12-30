//! Compare the already filtered suggestions. A shared topic never contributes
//! another occurrence to a pattern, even when both statements seem compatible.
use super::{unbullet, Suggestion, SuggestionEvidence, INLINE_TOKEN};
use crate::config::Config;
use crate::recall::reference::display_id;
use crate::tokenizer::Tokenizer;
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Serialize)]
struct Report<'a> {
    notice: &'static str,
    reviewed: usize,
    pairs: Vec<Pair<'a>>,
    omitted_pairs: usize,
}

#[derive(Serialize)]
struct Pair<'a> {
    shared_terms: Vec<[String; 2]>,
    evidence: [Quote<'a>; 2],
}

#[derive(Serialize)]
struct Quote<'a> {
    session_id: String,
    reference: &'a str,
    text: &'a str,
    ts: Option<f64>,
}

impl<'a> From<&'a SuggestionEvidence> for Quote<'a> {
    fn from(e: &'a SuggestionEvidence) -> Self {
        Self {
            session_id: display_id(&e.session_id),
            reference: &e.reference,
            text: &e.text,
            ts: e.ts,
        }
    }
}

struct Topics<'a> {
    literals: BTreeSet<&'a str>,
    words: Vec<(String, Vec<String>)>,
}

impl<'a> Topics<'a> {
    fn new(tokenizer: &Tokenizer, text: &'a str) -> Self {
        // Check the whole quote, including identifiers in the middle of a
        // long sentence that the search keyword budget may have skipped.
        let text = unbullet(text);
        let literals = text
            .split(|c: char| !c.is_ascii_alphanumeric() && !"_./\\-=".contains(c))
            .map(|s| s.trim_end_matches('.'))
            .filter(|s| {
                s.bytes().any(|b| b.is_ascii_digit())
                    || s.contains(['_', '.', '/', '\\', '-', '='])
                    || s.bytes().skip(1).any(|b| b.is_ascii_uppercase())
            })
            .chain(
                INLINE_TOKEN
                    .find_iter(text)
                    .map(|m| m.as_str().trim_matches('`')),
            )
            .collect();
        let topics = tokenizer.extract_topic_terms(text);
        let words = tokenizer
            .concepts(&tokenizer.expand_query(text), true)
            .into_iter()
            .filter_map(|group| {
                let word = group.terms.into_iter().next()?;
                if matches!(
                    word.as_str(),
                    "以后"
                        | "今后"
                        | "每次"
                        | "默认"
                        | "必须"
                        | "一律"
                        | "always"
                        | "never"
                        | "must"
                        | "every"
                        | "time"
                        | "default"
                        | "prefer"
                ) {
                    return None;
                }
                let aliases = tokenizer.synonyms_of(&word);
                (topics.keys().any(|t| t.eq_ignore_ascii_case(&word)) || !aliases.is_empty())
                    .then_some((word, aliases))
            })
            .collect();
        Self { literals, words }
    }

    fn shared(&self, other: &Self) -> Vec<[String; 2]> {
        if self.literals != other.literals {
            return Vec::new();
        }
        let mut used = BTreeSet::new();
        self.words
            .iter()
            .filter_map(|(left, aliases)| {
                let (right, _) = other.words.iter().find(|(right, _)| {
                    (left == right || aliases.contains(right)) && used.insert(right)
                })?;
                Some([left.clone(), right.clone()])
            })
            .collect()
    }
}

fn distinct<'a>(a: &'a Suggestion, b: &'a Suggestion) -> Option<[Quote<'a>; 2]> {
    let left = a.evidence.first()?;
    let right = b.evidence.first()?;
    let different = |x: &&SuggestionEvidence| x.session_id != left.session_id;
    if let Some(other) = b.evidence.iter().find(different) {
        Some([left.into(), other.into()])
    } else {
        Some([a.evidence.iter().find(different)?.into(), right.into()])
    }
}

impl Suggestion {
    /// Compare the same bounded list that `memory suggest` shows, in rank order.
    pub fn related<'a>(cfg: &Config, suggestions: &'a [Self]) -> impl Serialize + 'a {
        let tokenizer = Tokenizer::new(&cfg.domain_words, &cfg.synonyms);
        let topics: Vec<_> = suggestions
            .iter()
            .map(|s| Topics::new(&tokenizer, &s.text))
            .collect();
        let mut pairs = Vec::new();
        for (i, a) in suggestions.iter().enumerate() {
            for (j, b) in suggestions.iter().enumerate().skip(i + 1) {
                let shared_terms = topics[i].shared(&topics[j]);
                if shared_terms.len() >= 2 {
                    if let Some(evidence) = distinct(a, b) {
                        pairs.push(Pair {
                            shared_terms,
                            evidence,
                        });
                    }
                }
            }
        }
        pairs.sort_by_key(|pair| std::cmp::Reverse(pair.shared_terms.len()));
        let omitted_pairs = pairs.len().saturating_sub(20);
        pairs.truncate(20);
        Report {
            notice: "仅列出主题相关的用户原话，可能互相矛盾。请核对来源和适用条件，未合并或确认任何记忆。",
            reviewed: suggestions.len(),
            pairs,
            omitted_pairs,
        }
    }
}
