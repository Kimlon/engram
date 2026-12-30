//! One optional follow-up in the caller's existing read snapshot. Only a
//! quoted message can support a suggestion. Cross-turn term counts cannot.
use super::{append_quote, append_workspace};
use crate::config::Config;
use crate::extract::{budget_prefix, est_tokens};
use crate::model::SearchHit;
use crate::recall::{search, snippet, SearchMode, SearchOptions, SearchPage};
use crate::tokenizer::{QueryConcept, Tokenizer};
use anyhow::Result;
use std::path::Path;

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '.' | '-' | '/' | '\\'))
        .map(|s| s.trim_end_matches('.').trim_matches('-'))
        .filter(|s| !s.is_empty())
}

fn symbols(text: &str) -> impl Iterator<Item = &str> {
    tokens(text)
        .flat_map(|s| s.split(['/', '\\']))
        .filter(|s| !s.is_empty())
}

fn symbol_matches(term: &str, text: &str) -> bool {
    // A basename alone cannot distinguish two files such as src/env.json
    // and test/env.json. Allow a relative path within a full source path.
    if term.contains(['/', '\\']) {
        let path = term.replace('\\', "/");
        let relative = path.strip_prefix("./").unwrap_or(&path);
        return tokens(text).any(|token| {
            let value = token.replace('\\', "/");
            value == relative
                || (!relative.starts_with('/')
                    && value
                        .strip_suffix(relative)
                        .is_some_and(|base| base.ends_with('/')))
        });
    }
    // Dots are significant. Never promote v1.2.3 for 1.2. Only the v is optional.
    let version = term.strip_prefix('v').unwrap_or(term);
    let dotted = version.contains('.')
        && version
            .split('.')
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    symbols(text)
        .any(|word| word == term || (dotted && word.strip_prefix('v').unwrap_or(word) == version))
}

// Inspect the whole query, not just the first and last indexed terms.
// A pair like 007 -> 7 describes formatting; neither value names a code.
fn anchors(query: &str) -> Vec<String> {
    let numbers: Vec<_> = symbols(query)
        .filter(|word| word.bytes().all(|c| c.is_ascii_digit()))
        .collect();
    let formatting = matches!(numbers.as_slice(), [a, b]
        if a != b && a.trim_start_matches('0') == b.trim_start_matches('0')
        && ["变成", "变为", "转为", "->", "→"].iter().any(|s| query.contains(s)));
    tokens(query)
        .filter(|s| {
            if s.bytes().all(|b| b.is_ascii_digit()) {
                return !formatting;
            }
            s.contains(['_', '.', '-'])
                || (s.len() > 1 && s.contains(['/', '\\']))
                || s.bytes().any(|b| b.is_ascii_digit())
                || Tokenizer::split_identifier(s).len() > 1
        })
        .map(str::to_ascii_lowercase)
        .collect()
}

fn matching(groups: &[QueryConcept], text: &str) -> usize {
    groups
        .iter()
        .filter(|g| {
            if g.exact_symbol {
                symbol_matches(&g.terms[0], text)
            } else {
                g.matches(text)
            }
        })
        .count()
}

fn supported(query: &str, groups: &[QueryConcept], hit: &SearchHit) -> bool {
    if hit.reference.is_none() || hit.snippet.is_empty() {
        return false;
    }
    let text = hit.snippet.to_lowercase();
    if !groups
        .iter()
        .filter(|g| g.exact_symbol)
        .all(|g| symbol_matches(&g.terms[0], &text))
    {
        return false;
    }
    text.contains(&query.to_lowercase())
        || (!groups.is_empty()
            && matching(groups, &text) >= groups.len().div_ceil(2).max(2).min(groups.len()))
}

pub(super) fn needs_evidence(opts: &SearchOptions, page: &SearchPage) -> bool {
    let Some(hit) = page.hits.first() else {
        return true;
    };
    if page.direct_answer {
        return false;
    }
    if hit.reference.is_none() || hit.snippet.is_empty() {
        return true;
    }
    let text = hit.snippet.to_lowercase();
    if page.concepts.is_empty() {
        return !text.contains(&opts.query.to_lowercase());
    }
    matching(&page.concepts, &text) != page.concepts.len()
        || anchors(&opts.query)
            .iter()
            .any(|term| !symbol_matches(term, &text))
}

pub(super) struct Alternative {
    query_index: usize,
    overlap: usize,
    hit: SearchHit,
}

pub(super) fn lookup(
    cfg: &Config,
    root: &Path,
    opts: &SearchOptions,
    original: &SearchPage,
    queries: &[(usize, String)],
) -> Result<Vec<Alternative>> {
    let role = opts
        .role
        .or_else(|| snippet::speaker_query(&opts.query).map(|(r, _)| r));
    let anchors = anchors(&opts.query);
    let mut found = Vec::new();
    for (index, query) in queries {
        let request = SearchOptions {
            role,
            query: query.clone(),
            limit: 4,
            ..opts.clone()
        };
        let page = search(cfg, root, &request, SearchMode::Search)?;
        let mut best = None;
        for hit in page.hits {
            if !supported(query, &page.concepts, &hit) {
                continue;
            }
            let text = hit.snippet.to_lowercase();
            if !anchors.iter().all(|term| symbol_matches(term, &text)) {
                continue;
            }
            let overlap = matching(&original.concepts, &text);
            if best
                .as_ref()
                .is_none_or(|b: &Alternative| b.overlap < overlap)
            {
                best = Some(Alternative {
                    query_index: *index,
                    overlap,
                    hit,
                });
            }
        }
        found.extend(best);
    }
    // Within a query the ordinary ranking breaks ties. Independent BM25
    // values from different queries are not comparable.
    found.sort_by_key(|choice| std::cmp::Reverse(choice.overlap));
    found.dedup_by(|a, b| a.hit.canonical_id == b.hit.canonical_id);
    Ok(found)
}

pub(super) fn render(
    mut text: String,
    extra: Vec<Alternative>,
    local: &crate::recall::Workspace,
    budget: usize,
    sources: &mut Vec<String>,
) -> String {
    for choice in extra {
        let mut item = format!("补充检索 #{} · 请核对原意\n", choice.query_index);
        append_workspace(&mut item, &choice.hit, !local.only_root(&choice.hit.cwd));
        append_quote(&mut item, &choice.hit);
        if est_tokens(&text) + est_tokens(&item) > budget {
            let notice = "补充证据超出预算，请增加 max_tokens。\n";
            if est_tokens(&text) + est_tokens(notice) <= budget {
                text.push_str(notice);
            } else if sources.is_empty() {
                return budget_prefix(notice, budget).to_owned();
            }
            break;
        }
        text.push_str(&item);
        sources.push(choice.hit.canonical_id);
    }
    text
}
