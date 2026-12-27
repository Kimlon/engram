//! Lossless POS2 representation and tagging adapted from jieba-rs 0.12.1
//! (MIT, see LICENSE). See examples/pack_pos.rs for regeneration. The four
//! position classes B, M, E, S each occupy 64 consecutive states. B/S can
//! only follow E/S, and M/E can only follow B/M. The transition matrix
//! therefore needs just 128 columns per destination state.
use super::probability;
use std::{cell::RefCell, collections::HashMap, sync::LazyLock};

static MODEL: LazyLock<Model> = LazyLock::new(Model::decode);
const MIN: f32 = -1.0e20;
const PAIRS: usize = 89132;
const ROWS: usize = 8870;

struct Model {
    tags: [String; 64],
    scores: Vec<f32>,
    index: Vec<u16>,
    rows: Vec<u32>,
    states: Vec<u8>,
    emits: Vec<f32>,
}

impl Model {
    fn decode() -> Self {
        let buf = zstd::bulk::decompress(include_bytes!("pos.bin"), 279_306).unwrap();
        let mut bytes = buf.as_slice();
        let mut take = |n| bytes.split_off(..n).unwrap();
        let tags = std::array::from_fn(|_| {
            let n = take(1)[0] as usize;
            std::str::from_utf8(take(n)).unwrap().to_owned()
        });
        let mut index = vec![0u16; 65536];
        let mut row = 0;
        for (block, bytes) in take(65536 / 8).as_chunks::<8>().0.iter().enumerate() {
            let mut mask = u64::from_le_bytes(*bytes);
            while mask != 0 {
                row += 1;
                index[block * 64 + mask.trailing_zeros() as usize] = row;
                mask &= mask - 1;
            }
        }

        assert_eq!(usize::from(row), ROWS);

        // The upper range of codes marks the final state of a row.
        let final_code = take(1)[0];
        let symbols = take(256);
        let mut states = take(PAIRS).to_vec();

        // Emit tables come first, then transitions grouped by predecessor,
        // then initial scores. Impossible transitions have no stored rank.
        let mut offsets = [0; 256 + 256 + 1];
        let values = probability::decode(&mut bytes, &mut offsets, false);
        let mut scores = vec![MIN; 256 + 32768];
        let present = bytes.split_off(..scores.len() / 8).unwrap();
        for (block, mask) in present.as_chunks::<8>().0.iter().enumerate() {
            let mut left = u64::from_le_bytes(*mask);
            while left != 0 {
                let i = block * 64 + left.trailing_zeros() as usize;
                let group = if i < 256 {
                    512
                } else {
                    let class = (i - 256) / (64 * 128);
                    let first = if matches!(class, 0 | 3) { 128 } else { 0 };
                    256 + first + i % 128
                };
                let rank = usize::from(*bytes.split_off_first().unwrap());
                scores[i] = f32::from_bits(values[offsets[group] + rank]);
                left &= left - 1;
            }
        }

        let mut ranks = probability::Ranks::new(bytes, PAIRS);
        let mut rows = vec![0u32; ROWS + 2];
        // Row zero is empty. Finish each nonempty row at its last code,
        // restoring the original state order as we decode the rank stream.
        let mut next = 2;
        let emits = states
            .iter_mut()
            .enumerate()
            .map(|(i, code)| {
                rows[next] = (i + 1) as u32;
                next += usize::from(*code >= final_code);
                *code = symbols[usize::from(*code)];
                let rank = ranks.read();
                f32::from_bits(values[offsets[usize::from(*code)] + rank])
            })
            .collect();
        ranks.finish();
        assert_eq!(next, rows.len());
        Self {
            tags,
            scores,
            index,
            rows,
            states,
            emits,
        }
    }

    // Preserve upstream f32 addition order and first-predecessor tie breaking.
    // Store the winning path's longest span directly instead of backtracking.
    fn guess(&self, word: &str) -> &str {
        #[derive(Clone, Copy, Default)]
        struct Path {
            id: u8,
            score: f32,
            start: usize,
            longest: usize,
            tag: u8,
        }
        let mut prev = Vec::<Path>::new();
        let mut next = Vec::new();
        for (at, ch) in word.char_indices() {
            let Some(&ri) = self.index.get(ch as usize) else {
                return "x";
            };
            let mid = prev.partition_point(|p| p.id < 128);
            let ri = ri as usize;
            for i in self.rows[ri] as usize..self.rows[ri + 1] as usize {
                let id = self.states[i];
                let pos = id >> 6;
                let em = self.emits[i];
                let mut best = Path {
                    score: MIN,
                    ..Path::default()
                };
                if at == 0 {
                    best.score = self.scores[id as usize] + em;
                } else {
                    let from = if matches!(pos, 0 | 3) {
                        &prev[mid..]
                    } else {
                        &prev[..mid]
                    };
                    let base = 256 + 128 * (id as usize);
                    for p in from {
                        let t = self.scores[base + usize::from(p.id & 127)];
                        let score = p.score + t + em;
                        if t > MIN && score > best.score {
                            best = Path { score, ..*p };
                        }
                    }
                }
                if best.score <= MIN {
                    continue;
                }
                best.id = id;
                if matches!(pos, 0 | 3) {
                    best.start = at;
                }
                if pos >= 2 {
                    let len = at + ch.len_utf8() - best.start;
                    // Upstream keeps the last emitted span on an equal byte length.
                    if len >= best.longest {
                        best.longest = len;
                        best.tag = id & 63;
                    }
                }
                next.push(best);
            }
            if next.is_empty() {
                return "x";
            }
            std::mem::swap(&mut prev, &mut next);
            next.clear();
        }
        prev.iter()
            .rev()
            .filter(|p| p.id >= 128)
            .max_by(|a, b| a.score.total_cmp(&b.score))
            .map_or("x", |p| self.tags[p.tag as usize].as_str())
    }
}

// Only called on a Jieba matched block. Non-ASCII scalars in these blocks are Han.
pub(super) fn guess(word: &str) -> &'static str {
    if word.bytes().any(|b| b.is_ascii_alphabetic()) {
        return "eng";
    }
    if word.bytes().any(|b| b.is_ascii_digit()) {
        return "m";
    }
    if word.is_ascii() {
        return "x";
    }
    thread_local! {
        static CACHE: RefCell<HashMap<Box<str>, &'static str>> = RefCell::default();
    }
    CACHE.with_borrow_mut(|cache| {
        if word.len() > 32 {
            return MODEL.guess(word);
        }
        if let Some(&tag) = cache.get(word) {
            return tag;
        }
        let tag = MODEL.guess(word);
        if cache.len() >= 8192 {
            cache.clear();
        }
        cache.insert(word.into(), tag);
        tag
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn reproduces_exact_pos2_image() {
        let model = &*MODEL;
        let mut image = Vec::new();
        for n in [model.rows.len(), model.states.len(), 169, 0x504f5332] {
            image.extend((n as u32).to_le_bytes());
        }
        for n in model.scores.iter().chain(&model.emits) {
            image.extend(n.to_le_bytes());
        }
        for n in &model.rows {
            image.extend(n.to_le_bytes());
        }
        for n in &model.index {
            image.extend(n.to_le_bytes());
        }
        image.extend(&model.states);
        for t in &model.tags {
            image.push(t.len() as u8);
            image.extend(t.as_bytes());
        }
        image.extend([0; 3]);
        assert_eq!(image.len(), 744_504);
        assert_eq!(
            hex::encode(Sha256::digest(&image)),
            "bc65257e23ac6516e7bcdaf8823894373d4022bcc61f90630e9bfa7c2ad1c0a6"
        );
    }

    #[test]
    fn unknown_words_match_jieba_pos_including_rare_characters() {
        let reference = jieba_rs::Jieba::empty();
        for input in [
            "张尧创新办第一次云计算",
            "𠀀龘齉X01_%与李华",
            "杭州研究生命起源",
            "23.9%--C++",
            "缓存蓝色星河",
        ] {
            for tag in reference.tag(input, true) {
                assert_eq!(guess(tag.word), tag.tag, "{}", tag.word);
            }
        }
    }
}
