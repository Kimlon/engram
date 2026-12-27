//! Builtin HMM segmentation adapted from jieba-rs 0.12.1 (MIT, see LICENSE).
//! examples/pack_hmm.rs encodes the exact f32 bit patterns from jieba-macros.
use super::probability;
use std::sync::LazyLock;

const FIRST: char = '\u{4e00}';
const LAST: char = '\u{9fd5}';
const LOW: [usize; 4] = [1, 0, 0, 1];
const HIGH: [usize; 4] = [3, 2, 2, 3];
static HMM: LazyLock<Model> = LazyLock::new(Model::decode);

struct Model {
    init: [f32; 4],
    trans: [[f32; 4]; 4],
    emits: Vec<[f32; 4]>,
}

impl Model {
    fn decode() -> Self {
        const ROWS: usize = LAST as usize - FIRST as usize + 1;
        let packed = zstd::bulk::decompress(include_bytes!("hmm.bin"), 79_510).unwrap();
        let mut bytes = packed.as_slice();
        let mut row = || {
            std::array::from_fn(|_| {
                f32::from_le_bytes(bytes.split_off(..4).unwrap().try_into().unwrap())
            })
        };
        let init = row();
        let trans = std::array::from_fn(|_| row());
        let mut offsets = [0; 3];
        let values = probability::decode(&mut bytes, &mut offsets, true);
        // Each mask covers 16 rows. Unused bits in the last mask are zero.
        let present = bytes
            .split_off(..ROWS.div_ceil(16) * 8)
            .unwrap()
            .as_chunks::<8>()
            .0;
        let count = present
            .iter()
            .map(|mask| u64::from_le_bytes(*mask).count_ones() as usize)
            .sum();
        let mut ranks = probability::Ranks::new(bytes, count);
        let mut emits = vec![[-1e20; 4]; ROWS];
        // Begin and End share their table.
        let [a, b, c] = offsets;
        let starts = [a, a, b, c];
        for (rows, &mask) in emits.as_flattened_mut().chunks_mut(64).zip(present) {
            let mut bits = u64::from_le_bytes(mask);
            while bits != 0 {
                let i = bits.trailing_zeros() as usize;
                let offset = starts[i % 4];
                rows[i] = f32::from_bits(values[offset + ranks.read()]);
                bits &= bits - 1;
            }
        }
        ranks.finish();
        Self { init, trans, emits }
    }

    // Begin=0, End=1, Middle=2, Single=3. The short paths only score
    // complete words. Unknown emissions use the same finite sentinel as Jieba.
    fn han(&self, text: &str, start: usize, emit: &mut impl FnMut(usize, usize)) {
        let n = text.len() / 3;
        let mut rows = text
            .chars()
            .map(|c| self.emits[c as usize - FIRST as usize]);
        let first = rows.next().unwrap();
        let t = &self.trans;
        let mut v: [f32; 4] = std::array::from_fn(|i| self.init[i] + first[i]);
        if n <= 3 {
            let b = rows.next().unwrap();
            let be = v[0] + t[0][1] + b[1];
            let ss = v[3] + t[3][3] + b[3];
            if n == 2 {
                if be > ss {
                    emit(start, start + 2);
                } else {
                    emit(start, start + 1);
                    emit(start + 1, start + 2);
                }
                return;
            }
            let c = rows.next().unwrap();
            let sbe = v[3] + t[3][0] + b[0] + t[0][1] + c[1];
            let bme = v[0] + t[0][2] + b[2] + t[2][1] + c[1];
            let bes = be + t[1][3] + c[3];
            let sss = ss + t[3][3] + c[3];
            if sbe.max(bme) > bes.max(sss) {
                if sbe > bme {
                    emit(start, start + 1);
                    emit(start + 1, start + 3);
                } else {
                    emit(start, start + 3);
                }
            } else {
                if bes > sss {
                    emit(start, start + 2);
                } else {
                    emit(start, start + 1);
                    emit(start + 1, start + 2);
                }
                emit(start + 2, start + 3);
            }
            return;
        }

        let mut stack = [0u8; 64];
        let mut heap;
        let path = if n <= stack.len() {
            &mut stack[..n]
        } else {
            heap = vec![0; n];
            &mut heap[..]
        };
        // Compare after adding the emission to both predecessors. Floating-point
        // rounding can turn different predecessor scores into a tie.
        for (mask, e) in path[1..].iter_mut().zip(rows) {
            let mut lane = |s: usize| {
                let lo = LOW[s];
                let hi = HIGH[s];
                let a = v[lo] + t[lo][s] + e[s];
                let b = v[hi] + t[hi][s] + e[s];
                if a > b {
                    *mask |= 1 << s;
                    a
                } else {
                    b
                }
            };
            v = [lane(0), lane(1), lane(2), lane(3)];
        }
        let mut state = if v[1] > v[3] { 1 } else { 3 };
        for entry in path.iter_mut().rev() {
            let mask = *entry;
            *entry = state as u8;
            state = if mask & (1 << state) != 0 {
                LOW[state]
            } else {
                HIGH[state]
            };
        }
        let mut begin = start;
        for (i, &state) in path.iter().enumerate() {
            match state {
                0 => begin = start + i,
                1 => emit(begin, start + i + 1),
                3 => emit(start + i, start + i + 1),
                _ => {}
            }
        }
    }
}

fn han(c: char) -> bool {
    (FIRST..=LAST).contains(&c)
}

// Input is one matched block or subrun. Return half-open character offsets.
pub(super) fn cut(mut run: &str, mut emit: impl FnMut(usize, usize)) {
    let mut at = 0;
    while let Some(first) = run.chars().next() {
        if han(first) {
            let n = run.chars().take_while(|&c| han(c)).count();
            if n == 1 {
                emit(at, at + 1);
            } else {
                HMM.han(&run[..n * 3], at, &mut emit);
            }
            run = &run[n * 3..];
            at += n;
        } else if first.is_ascii_alphanumeric() {
            // Join ._- only between two alphanumerics and retain a single trailing %.
            let b = run.as_bytes();
            let mut end = 1;
            while end < b.len() {
                if b[end].is_ascii_alphanumeric() {
                    end += 1;
                } else if matches!(b[end], b'.' | b'_' | b'-')
                    && b.get(end + 1).is_some_and(u8::is_ascii_alphanumeric)
                {
                    end += 2;
                } else {
                    break;
                }
            }
            end += usize::from(b.get(end) == Some(&b'%'));
            emit(at, at + end);
            run = &run[end..];
            at += end;
        } else {
            let end = run
                .find(|c: char| han(c) || c.is_ascii_alphanumeric())
                .unwrap_or(run.len());
            let n = run[..end].chars().count();
            emit(at, at + n);
            run = &run[end..];
            at += n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn exact_model_and_segmentation_on_short_long_and_mixed_runs() {
        let mut hash = Sha256::new();
        for row in std::iter::once(&HMM.init)
            .chain(&HMM.trans)
            .chain(&HMM.emits)
        {
            for v in row {
                hash.update(v.to_le_bytes());
            }
        }
        assert_eq!(
            hex::encode(hash.finalize()),
            "8a63424f949078a1a2728adfd66b3d9b30d9441a8b68346f3aa8ef0d7fccf8e5"
        );
        let reference = jieba_rs::Jieba::empty();
        for text in [
            "杭研",
            "小明",
            "中国人",
            "我喜欢",
            "龘齉𠀀",
            "A__B%+C_2-1.0%-鹿𠀀字",
            "㐀㐁𠀀ABC",
            &"神秘新词".repeat(32),
        ] {
            let mut words = Vec::new();
            cut(text, |a, b| words.push((a, b)));
            let expected = reference
                .cut(text, true)
                .iter()
                .map(|t| (t.start, t.end))
                .collect::<Vec<_>>();
            assert_eq!(words, expected, "{text}");
        }
    }
}
