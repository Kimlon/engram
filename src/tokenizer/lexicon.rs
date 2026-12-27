//! Jieba's maximum-probability segmentation with a paged, immutable base
//! and a separate trie for domain words. Unknown runs use Jieba's original
//! HMM and POS models. See LICENSE for the upstream MIT notices.
use super::{dictionary::DICT, hmm, pos};
use std::collections::HashMap;

const DOMAIN_FREQ: u32 = 10_000;

#[derive(Default)]
struct Domain {
    edges: HashMap<(usize, char), usize>,
    tags: HashMap<usize, &'static str>,
}

impl Domain {
    fn add(&mut self, word: &str, tag: &'static str) {
        let mut node = 0;
        for c in word.chars() {
            let next = self.edges.len() + 1;
            node = *self.edges.entry((node, c)).or_insert(next);
        }
        self.tags.insert(node, tag);
    }

    fn prefixes(&self, text: &str, mut visit: impl FnMut(usize, &'static str)) {
        if self.edges.is_empty() {
            return;
        }
        let mut node = 0;
        for (i, c) in text.chars().enumerate() {
            let Some(&next) = self.edges.get(&(node, c)) else {
                break;
            };
            node = next;
            if let Some(&tag) = self.tags.get(&node) {
                visit(i + 1, tag);
            }
        }
    }

    fn tag(&self, text: &str) -> Option<&'static str> {
        if self.edges.is_empty() {
            return None;
        }
        let mut node = 0;
        for c in text.chars() {
            node = *self.edges.get(&(node, c))?;
        }
        self.tags.get(&node).copied()
    }
}

pub(super) struct Lexicon {
    domain: Domain,
    log_total: f64,
}

#[derive(Clone, Copy, Default)]
struct Step {
    score: f64,
    len: usize,
    tag: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Standard,
    Search,
    Tags,
}

#[derive(Clone, Copy)]
pub(super) struct Token<'a> {
    pub word: &'a str,
    pub tag: &'a str,
}

// The block alphabet used by jieba-rs 0.12.1 differs from Engram's broader
// downstream CJK filter. In particular, Japanese kana split these blocks.
fn in_block(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, '+' | '#' | '&' | '.' | '_' | '%' | '-')
        || matches!(c as u32, 0x4e00..=0x9fff | 0x3400..=0x4dbf | 0xf900..=0xfaff
            | 0x20000..=0x2a6df | 0x2a700..=0x2ebef | 0x2f800..=0x2fa1f)
}

impl Lexicon {
    // Tokenizer has already trimmed and deduplicated the domain words.
    pub(super) fn new(words: &[String]) -> Self {
        let mut domain = Domain::default();
        let mut total = u64::from(DICT.total);
        for word in words {
            // add_word replaces frequency but preserves an existing POS.
            let (old, tag) = DICT.lookup(word).unwrap_or((0, "nz"));
            total = total + u64::from(DOMAIN_FREQ) - u64::from(old);
            domain.add(word, tag);
        }
        Self {
            domain,
            log_total: (total as f64).ln(),
        }
    }

    fn tag(&self, word: &str) -> Option<&'static str> {
        self.domain
            .tag(word)
            .or_else(|| DICT.lookup(word).map(|(_, tag)| tag))
    }

    fn route(&self, text: &str, offsets: &[usize], steps: &mut Vec<Step>) {
        let n = offsets.len() - 1;
        steps.clear();
        steps.resize(n + 1, Step::default());
        for i in (0..n).rev() {
            let mut best = Step {
                score: f64::NEG_INFINITY,
                ..Step::default()
            };
            let mut consider = |len: usize, freq: u32, tag| {
                let score = (freq as f64).ln() - self.log_total + steps[i + len].score;
                if score > best.score || (score == best.score && len > best.len) {
                    best = Step {
                        score,
                        len,
                        tag: Some(tag),
                    };
                }
            };
            let rest = &text[offsets[i]..];
            DICT.prefixes(rest, |len, freq, tag| {
                if self
                    .domain
                    .tag(&text[offsets[i]..offsets[i + len]])
                    .is_none()
                {
                    consider(len, freq, tag);
                }
            });
            self.domain
                .prefixes(rest, |len, tag| consider(len, DOMAIN_FREQ, tag));
            if best.len == 0 {
                best = Step {
                    score: steps[i + 1].score - self.log_total,
                    len: 1,
                    tag: None,
                };
            }
            steps[i] = best;
        }
    }

    fn block<'a>(
        &self,
        text: &'a str,
        offsets: &[usize],
        steps: &[Step],
        mode: Mode,
        out: &mut Vec<Token<'a>>,
    ) {
        let n = offsets.len() - 1;
        let slice = |a: usize, b: usize| &text[offsets[a]..offsets[b]];
        let mut emit = |x: usize, end: usize, tag| {
            let word = slice(x, end);
            if mode == Mode::Search {
                if word.bytes().any(|c| matches!(c, b'.' | b'_' | b'-')) {
                    for part in word.split(['.', '_', '-']) {
                        if part.len() >= 2 && part.bytes().any(|c| c.is_ascii_alphabetic()) {
                            out.push(Token {
                                word: part,
                                tag: "",
                            });
                        }
                    }
                }
                for len in [2, 3] {
                    if end - x > len {
                        for start in x..=end - len {
                            let gram = slice(start, start + len);
                            if self.tag(gram).is_some() {
                                out.push(Token {
                                    word: gram,
                                    tag: "",
                                });
                            }
                        }
                    }
                }
            }
            out.push(Token { word, tag });
        };
        let mut i = 0;
        while i < n {
            let start = i;
            if steps[i].len > 1 {
                i += steps[i].len;
                emit(start, i, steps[start].tag.unwrap());
                continue;
            }
            // Consecutive one-character steps go through the HMM unless
            // the entire run already appears in the dictionary.
            while i < n && steps[i].len == 1 {
                i += 1;
            }
            let run = slice(start, i);
            if i - start == 1 || self.tag(run).is_some() {
                for (j, step) in steps.iter().enumerate().take(i).skip(start) {
                    let known: Option<&'a str> = step.tag;
                    let tag = known.unwrap_or_else(|| {
                        if mode == Mode::Tags {
                            pos::guess(slice(j, j + 1))
                        } else {
                            ""
                        }
                    });
                    emit(j, j + 1, tag);
                }
            } else {
                hmm::cut(run, |a, b| {
                    let tag = if mode == Mode::Tags {
                        let word = slice(start + a, start + b);
                        self.tag(word).unwrap_or_else(|| pos::guess(word))
                    } else {
                        ""
                    };
                    emit(start + a, start + b, tag);
                });
            }
        }
    }

    pub(super) fn tokens<'a>(&self, text: &'a str, mode: Mode) -> Vec<Token<'a>> {
        self.segment(text, mode, false)
    }

    // Engram extracts ASCII terms separately. In the CJK pass an all-ASCII
    // block can only separate two OOV runs. Keep that boundary, and leave
    // mixed blocks (including custom domain words) completely intact.
    pub(super) fn cjk_tokens<'a>(&self, text: &'a str, mode: Mode) -> Vec<Token<'a>> {
        self.segment(text, mode, true)
    }

    fn segment<'a>(&self, text: &'a str, mode: Mode, cjk_only: bool) -> Vec<Token<'a>> {
        let mut out = Vec::new();
        let mut offsets = Vec::new();
        let mut steps = Vec::new();
        // Only the value of each token is observed in the CJK pass. Reuse
        // identical block results within this text, without retaining any
        // user input between calls. Each occurrence still emits every cut.
        let mut recent = [("", 0, 0); 8];
        let mut slot = 0;
        let reuse = cjk_only && text.len() >= 256;
        let mut chars = text.char_indices().peekable();
        while let Some((start, c)) = chars.next() {
            if !in_block(c) {
                if c == '\r' {
                    chars.next_if(|&(_, c)| c == '\n');
                }
                let end = chars.peek().map_or(text.len(), |&(at, _)| at);
                let word = &text[start..end];
                let tag = if mode == Mode::Tags && !self.domain.edges.is_empty() {
                    self.tag(word).unwrap_or("x")
                } else {
                    "x"
                };
                out.push(Token { word, tag });
                continue;
            }
            offsets.clear();
            offsets.push(start);
            while let Some((at, _)) = chars.next_if(|&(_, c)| in_block(c)) {
                offsets.push(at);
            }
            let end = chars.peek().map_or(text.len(), |&(at, _)| at);
            if cjk_only && end - start == offsets.len() {
                out.push(Token {
                    word: &text[start..end],
                    tag: "",
                });
                continue;
            }
            let block = &text[start..end];
            if reuse {
                if let Some(&(_, from, to)) = recent.iter().find(|r| r.0 == block) {
                    out.extend_from_within(from..to);
                    continue;
                }
            }
            let from = out.len();
            offsets.push(end);
            self.route(&text[..end], &offsets, &mut steps);
            self.block(text, &offsets, &steps, mode, &mut out);
            if reuse {
                recent[slot] = (block, from, out.len());
                slot = (slot + 1) % recent.len();
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jieba_rs::Jieba;

    fn check(old: &Jieba, new: &Lexicon, input: &str) {
        let words = |mode| {
            new.tokens(input, mode)
                .into_iter()
                .map(|t| t.word)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            words(Mode::Standard),
            old.cut(input, true)
                .iter()
                .map(|t| t.word)
                .collect::<Vec<_>>(),
            "{input}"
        );
        assert_eq!(
            words(Mode::Search),
            old.cut_for_search(input, true)
                .iter()
                .map(|t| t.word)
                .collect::<Vec<_>>(),
            "{input}"
        );
        assert_eq!(
            new.tokens(input, Mode::Tags)
                .iter()
                .map(|t| (t.word, t.tag))
                .collect::<Vec<_>>(),
            old.tag(input, true)
                .iter()
                .map(|t| (t.word, t.tag))
                .collect::<Vec<_>>(),
            "{input}"
        );
    }

    #[test]
    fn matches_reference_with_and_without_domain_overrides() {
        let mut old = Jieba::new();
        for words in [
            vec![],
            vec![
                "南京",
                "长江大桥",
                "蓝色星河",
                "云原生DB",
                "𠀀云",
                "C++",
                "。",
                "我是一个超过十六个汉字的超长领域定制词",
            ],
        ] {
            let words: Vec<String> = words.into_iter().map(String::from).collect();
            for w in &words {
                old.add_word(w, Some(10_000), Some("nz"));
            }
            let new = Lexicon::new(&words);
            for text in [
                "",
                "南京市长江大桥，研究生命起源。",
                "蓝色星河云原生DB鉴权与登录态缓存",
                "我是一个超过十六个汉字的超长领域定制词和第二个",
                "语音识别API_v1.2-rc3 C++ 和 node.js，AT&T",
                "杭研大厦，小明硕士毕业于中国科学院计算所，后在日本京都大学深造",
                "𠀀云𠀀𠀁，㐀\u{4dbf}\u{4dc0}\u{9fff}あいう한글\u{fa00}🙂\r\n!99.5% #ABC",
                "字A汉~\n手&工+E-mail新冠肺炎张三丰",
                "百度一带一路金融创新数据库日志解析",
            ] {
                check(&old, &new, text);
            }
            check(
                &old,
                &new,
                &"中华人民共和国科技创新开发区与人机协作⼀深圳".repeat(180),
            );
        }
    }
}
