//! Regenerate the lossless embedded dictionary from jieba-rs 0.12.1 (MIT, see LICENSE).
//! cargo run --locked --example pack_lexicon -- /path/to/jieba-rs-0.12.1/src/data/dict.txt /tmp/lexicon.bin
//! Compare the output with src/tokenizer/lexicon.bin. Neither a registry checkout
//! nor this tool is needed to build, install or run Engram.

#[path = "../src/tokenizer/format.rs"]
mod format;

use format::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::{env, fs};

const DICT_SHA256: &str = "139519822fe8ab9e10d9d07e68ea0451045380aedaf54ecc51e2a28c6b42a13f";
const MAX_TAGS: usize = 56;

// Approximate a log2 probability in fixed point by normalizing the top
// eight mantissa bits. No platform-specific floating-point math is needed.
fn logprob(n: u32) -> u32 {
    let e = n.ilog2();
    (e << 8) + (((n as u64) << 8) >> e) as u32
}
// Assign each histogram to the least expensive smoothed model, then
// rebuild those models. Fixed seeds and stable tie breaking keep the
// generated asset deterministic. Small samples share a fallback class.
fn partition<const N: usize>(hist: &[[u32; N]], k: usize, min: u32) -> Vec<u8> {
    let weights: Vec<_> = hist.iter().map(|r| r.iter().sum::<u32>()).collect();
    let mut class: Vec<u8> = (0..hist.len())
        .map(|i| if weights[i] >= min { (i % k) as u8 } else { 0 })
        .collect();
    let mut totals = vec![[0; N]; k];
    let mut costs = vec![[0; N]; k];
    for _ in 0..12 {
        totals.fill([0; N]);
        for (r, &a) in hist.iter().zip(&class) {
            for (dest, &x) in totals[a as usize].iter_mut().zip(r) {
                *dest += x;
            }
        }
        for (model, tot) in costs.iter_mut().zip(&totals) {
            let base = logprob(tot.iter().sum::<u32>() + N as u32);
            for (slot, &n) in model.iter_mut().zip(tot) {
                *slot = base - logprob(n + 1);
            }
        }
        let mut moves = 0;
        for (i, row) in hist.iter().enumerate() {
            if weights[i] < min {
                continue;
            }
            let closest = (0..k)
                .min_by_key(|&j| {
                    row.iter()
                        .zip(&costs[j])
                        .map(|(&x, &c)| u64::from(x) * u64::from(c))
                        .sum::<u64>()
                })
                .unwrap() as u8;
            if class[i] != closest {
                moves += 1;
                class[i] = closest;
            }
        }
        if moves == 0 {
            break;
        }
    }
    class
}

// Group similar logical contexts without mixing different kinds of
// symbols. The runtime decoder only needs a single byte lookup.
fn merge_models(pages: &mut [Page], out: &mut Vec<u8>) {
    let mut hist = vec![[0; 256]; CONTEXTS - DIRECT];
    for f in pages.iter().flat_map(|p| &p.fields) {
        if f.model >= DIRECT {
            hist[f.model - DIRECT][f.symbol as usize] += 1;
        }
    }
    let mut map = Vec::with_capacity(hist.len());
    let mut base = DIRECT;
    for (from, to, count) in [
        (SHAPE, FREQUENCY, SHAPE_MODELS),
        (FREQUENCY, TAG, FREQUENCY_MODELS),
        (TAG, CONTEXTS, TAG_MODELS),
    ] {
        let classes = partition(&hist[from - DIRECT..to - DIRECT], count, 1);
        map.extend(
            classes
                .into_iter()
                .map(|v| u8::try_from(base + usize::from(v)).unwrap()),
        );
        base += count;
    }
    for f in pages.iter_mut().flat_map(|p| &mut p.fields) {
        if f.model >= DIRECT {
            f.model = usize::from(map[f.model - DIRECT]);
        }
    }
    out.extend(map);
}

struct Word {
    tail: Vec<u16>,
    freq: u32,
    tag: u8,
}

// Each symbol uses a learned probability interval. For integers, encode the
// exponent and top two bits as the symbol and store the remaining bits verbatim.
struct Field {
    model: usize,
    symbol: u8,
    raw: u32,
    bits: u32,
}

fn symbol(model: usize, symbol: u8) -> Field {
    Field {
        model,
        symbol,
        raw: 0,
        bits: 0,
    }
}

fn number(model: usize, value: u32) -> Field {
    let n = value + 4;
    let bits = n.ilog2() - 2;
    Field {
        model,
        symbol: (4 * bits + (n >> bits) - 4) as u8,
        raw: n & ((1 << bits) - 1),
        bits,
    }
}

struct Page {
    first: u16,
    words: u16,
    fields: Vec<Field>,
}

impl Page {
    fn append(
        &mut self,
        first: u16,
        previous: u16,
        words: &[Word],
        pairs: &[Vec<u16>],
        head: u8,
        tails: &[u8],
    ) {
        self.words += u16::try_from(words.len()).unwrap();
        self.fields.push(number(FIRST, (first - previous).into()));
        self.fields.push(number(COUNT, words.len() as u32));
        if words.len() >= HEAD_MIN {
            self.fields.push(symbol(HEAD, head));
        } else {
            assert_eq!(head, 0);
        }
        let mut last: &[u16] = &[];
        let mut previous_tag = NO_TAG;
        let mut shared = false;
        let mut unigram = 0;
        for w in words {
            let same = last.iter().zip(&w.tail).take_while(|(a, b)| a == b).count();
            let suffix = &w.tail[same..];
            assert!(w.tail.len() <= 15);
            self.fields.push(symbol(
                shape(last.len(), previous_tag, head, shared),
                (16 * same + suffix.len()) as u8,
            ));
            let mut previous_rank = 0;
            for (i, &c) in w.tail.iter().enumerate() {
                let row = if i == 0 {
                    &[][..]
                } else {
                    &pairs[previous_rank][..]
                };
                if i == same && i < last.len() {
                    let model = gap(same, words.len(), last[i], row.len());
                    self.fields.push(number(model, (c - last[i] - 1).into()));
                } else if i >= same {
                    let model = if i == 0 {
                        CHAR
                    } else {
                        successor_model(row.len())
                    };
                    self.fields.push(number(model, c.into()));
                }
                previous_rank = successor(row, c) as usize;
            }
            let class = w.tail.len().min(3);
            let context = pos(class, previous_tag, head, tails[previous_rank]);
            self.fields.push(symbol(context, w.tag));
            previous_tag = w.tag;
            shared = same > 0;
            if class == 0 {
                unigram = w.freq;
            }
            self.fields.push(number(
                frequency(class, w.tag, unigram, words.len()),
                w.freq,
            ));
            last = &w.tail;
        }
    }

    fn compress(&self, tables: &[Vec<(u32, u32)>]) -> Vec<u8> {
        let mut state = LOWER;
        let mut bytes = Vec::new();
        // The encoder is a stack. Put in the last field first.
        for f in self.fields.iter().rev() {
            while state >= (LOWER >> f.bits) << 8 {
                bytes.push(state as u8);
                state >>= 8;
            }
            state = (state << f.bits) | f.raw;
            let (base, width) = tables[f.model][f.symbol as usize];
            while state >= ((LOWER >> PRECISION) << 8) * width {
                bytes.push(state as u8);
                state >>= 8;
            }
            state = ((state / width) << PRECISION) + state % width + base;
        }
        bytes.extend(state.to_be_bytes());
        bytes.reverse();
        bytes
    }
}

fn push_u16(out: &mut Vec<u8>, n: usize) {
    out.extend(u16::try_from(n).unwrap().to_le_bytes());
}

fn tables(pages: &[Page], directory: &Page, out: &mut Vec<u8>) -> Vec<Vec<(u32, u32)>> {
    let mut counts = [[0u32; 256]; MODELS];
    for f in pages.iter().chain([directory]).flat_map(|p| &p.fields) {
        counts[f.model][f.symbol as usize] += 1;
    }
    counts
        .into_iter()
        .map(|mut hist| {
            // Partitioning can leave an unreferenced table.
            if hist.iter().all(|&c| c == 0) {
                hist[0] = 1;
            }
            // Give each used symbol at least one slot. Assign the rest by
            // highest count per next half-slot, using only integer arithmetic
            // to keep the static tables reproducible across targets.
            let used: Vec<_> = (0..hist.len()).filter(|&i| hist[i] > 0).collect();

            let mut widths = hist.map(|n| u32::from(n > 0));
            for _ in used.len()..SCALE as usize {
                let mut best = used[0];
                for &i in &used[1..] {
                    if hist[i] * (2 * widths[best] + 1) > hist[best] * (2 * widths[i] + 1) {
                        best = i;
                    }
                }
                widths[best] += 1;
            }
            let mut cursor = 0;
            let mut next = 0;
            widths
                .into_iter()
                .enumerate()
                .map(|(i, width)| {
                    if width == 0 {
                        return (0, 0);
                    }
                    // Most symbols are consecutive and their widths
                    // fit in seven bits. Reserve 255 for absolute entries.
                    let code = (i - next) * 128 + width as usize - 1;
                    if width <= 128 && code < 255 {
                        out.push(code as u8);
                    } else {
                        out.push(255);
                        out.push(i as u8);
                        push_u16(out, width as usize);
                    }
                    next = i + 1;
                    cursor += width;
                    (cursor - width, width)
                })
                .collect()
        })
        .collect()
}

fn main() {
    let args: Vec<_> = env::args_os().collect();
    assert_eq!(args.len(), 3, "usage: pack_lexicon dict.txt lexicon.bin");
    let input = fs::read_to_string(&args[1]).unwrap();
    assert_eq!(hex::encode(Sha256::digest(&input)), DICT_SHA256);
    // Keep the common tags used by the prediction contexts at stable IDs.
    let mut tags = vec!["n", "nr", "v", "i", "l", "ns", "m"];
    let mut groups = BTreeMap::<u16, Vec<Word>>::new();
    let mut total = 0u32;
    for line in input.lines() {
        let mut fields = line.split_ascii_whitespace();
        let mut chars = fields
            .next()
            .unwrap()
            .chars()
            .map(|c| u16::try_from(c as u32).unwrap());
        let first = chars.next().unwrap();
        let tail: Vec<_> = chars.collect();
        let freq: u32 = fields.next().unwrap().parse().unwrap();
        total += freq;
        let pos = fields.next().unwrap();
        let tag = tags.iter().position(|&s| s == pos).unwrap_or_else(|| {
            tags.push(pos);
            tags.len() - 1
        });
        groups.entry(first).or_default().push(Word {
            tail,
            freq,
            tag: u8::try_from(tag).unwrap(),
        });
    }
    assert!(tags.len() <= MAX_TAGS);
    let mut out = MAGIC.to_vec();
    out.extend(total.to_le_bytes());
    push_u16(&mut out, tags.len());
    for pos in tags {
        out.push(pos.len() as u8);
        out.extend(pos.as_bytes());
    }
    // Give the first rank in each suffix extra weight: it determines
    // both ordering and the gaps between adjacent prefixes.
    let mut counts = BTreeMap::<u16, u32>::new();
    for words in groups.values() {
        let mut prev: &[u16] = &[];
        for w in words {
            let same = prev.iter().zip(&w.tail).take_while(|(x, y)| x == y).count();
            for (i, &c) in w.tail.iter().enumerate().skip(same) {
                *counts.entry(c).or_default() += if i == 0 { 2 } else { 1 };
            }
            prev = &w.tail;
        }
    }
    let mut alphabet: Vec<_> = counts.into_iter().collect();
    alphabet.sort_by_key(|&(c, n)| (std::cmp::Reverse(n), c));
    push_u16(&mut out, alphabet.len());
    let mut ranks = BTreeMap::new();
    for (rank, (ch, _)) in alphabet.into_iter().enumerate() {
        out.extend(ch.to_le_bytes());
        ranks.insert(ch, rank as u16);
    }

    // Count each edge of a suffix trie once. A repeated prefix already
    // shares the previous word's ranks and costs no new character field.
    let mut edges = vec![BTreeMap::new(); ranks.len()];
    let mut head_hist = vec![[0; 3 * MAX_TAGS]; groups.len()];
    let mut tail_hist = vec![[0; 3 * MAX_TAGS]; ranks.len()];
    for (head, words) in head_hist.iter_mut().zip(groups.values_mut()) {
        for w in words.iter_mut() {
            for c in &mut w.tail {
                *c = ranks[c];
            }
            if let Some(&v) = w.tail.last() {
                let j = usize::from(w.tag) + (w.tail.len().min(3) - 1) * MAX_TAGS;
                head[j] += 1;
                tail_hist[v as usize][j] += 1;
            }
        }
        words.sort_unstable_by(|a, b| a.tail.cmp(&b.tail));
        let mut prev: &[u16] = &[];
        for w in words {
            let same = prev.iter().zip(&w.tail).take_while(|(x, y)| x == y).count();
            for i in same.max(1)..w.tail.len() {
                *edges[w.tail[i - 1] as usize]
                    .entry(w.tail[i])
                    .or_insert(0usize) += 1;
            }
            prev = &w.tail;
        }
    }
    let heads = partition(&head_hist, HEAD_CLASSES, HEAD_MIN as u32);
    let tails = partition(&tail_hist, TAIL_CLASSES, 6);
    // Give frequently observed transitions the cheapest ranks. Within
    // each tier, sort by global rank so the stored deltas stay small.
    let pairs: Vec<Vec<u16>> = edges
        .into_iter()
        .map(|row| {
            // Require more evidence to predict common characters, which
            // already have inexpensive global ranks.
            let common = row.values().filter(|&&n| n >= 3).count();
            let mut entries: Vec<_> = row
                .into_iter()
                .filter_map(|(c, n)| {
                    let rank = usize::from(c);
                    let threshold = 3
                        + usize::from(rank < common * 8)
                        + usize::from(rank < common * 2)
                        + usize::from(rank < common);
                    let tier = u8::from(n < threshold * 3) + u8::from(n < threshold * 9);
                    (n >= threshold).then_some((tier, c))
                })
                .collect();
            entries.sort_unstable();
            entries.into_iter().map(|(_, c)| c).collect()
        })
        .collect();
    let mut directory = Page {
        first: 0,
        words: 0,
        fields: Vec::new(),
    };
    for (row, &tail) in pairs.iter().zip(&tails) {
        directory.fields.push(symbol(TAIL, tail));
        directory.fields.push(number(PAIR_COUNT, row.len() as u32));
        let mut prev = 0;
        for &v in row {
            // A tier change may decrease the rank. Store the exact u16
            // difference modulo 2^16 instead of adding a separate marker.
            directory
                .fields
                .push(number(PAIR_GAP, v.wrapping_sub(prev).into()));
            prev = v;
        }
    }
    let mut pages = Vec::<Page>::new();
    let mut previous = 0;
    for ((first, mut words), head) in groups.into_iter().zip(heads) {
        for w in &mut words {
            // Work backwards so each lookup sees the original predecessor.
            for i in (1..w.tail.len()).rev() {
                let row = &pairs[w.tail[i - 1] as usize];
                w.tail[i] = match row.iter().position(|&v| v == w.tail[i]) {
                    Some(idx) => idx as u16,
                    None => row.len() as u16 + w.tail[i],
                }
            }
        }
        words.sort_unstable_by(|a, b| a.tail.cmp(&b.tail));
        if pages
            .last()
            .is_none_or(|p| p.words as usize + words.len() > PAGE_WORDS)
        {
            pages.push(Page {
                first,
                words: 0,
                fields: Vec::new(),
            });
            previous = first;
        }
        pages
            .last_mut()
            .unwrap()
            .append(first, previous, &words, &pairs, head, &tails);
        previous = first;
    }
    // Store page keys and group sizes alongside the successor lists.
    // The common case is a page that is almost full.
    let mut first = 0;
    for page in &pages {
        directory
            .fields
            .push(number(PAGE_FIRST, (page.first - first).into()));
        first = page.first;
        let words = usize::from(page.words);
        let size = if words <= PAGE_WORDS {
            PAGE_WORDS - words
        } else {
            words
        };
        directory.fields.push(number(PAGE_COUNT, size as u32));
    }
    merge_models(&mut pages, &mut out);
    let models = tables(&pages, &directory, &mut out);
    push_u16(&mut out, pairs.iter().map(Vec::len).sum());
    let encoded = directory.compress(&models);
    push_u16(&mut out, encoded.len());
    out.extend(encoded);
    push_u16(&mut out, pages.len());
    let mut data = Vec::new();
    for page in &pages {
        let encoded = page.compress(&models);
        push_u16(&mut out, encoded.len());
        data.extend(encoded);
    }
    out.extend(data);
    println!("{} pages, {} bytes", pages.len(), out.len());
    let mut file = fs::File::create_new(&args[2]).unwrap();
    std::io::Write::write_all(&mut file, &out).unwrap();
}
