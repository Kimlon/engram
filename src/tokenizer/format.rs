//! On-disk constants shared by the offline packer and the embedded dictionary.
//! All header integers are little endian. The page streams are byte-oriented rANS.

pub const MAGIC: &[u8] = b"EJ07";
pub const PRECISION: u32 = 10;
pub const SCALE: u32 = 1 << PRECISION;
pub const LOWER: u32 = 1 << 23;

pub const FIRST: usize = 0;
pub const COUNT: usize = 1;
pub const PAIR_COUNT: usize = 2;
pub const PAIR_GAP: usize = 3;
pub const HEAD: usize = 4;
pub const TAIL: usize = 5;
pub const PAGE_FIRST: usize = 6;
pub const PAGE_COUNT: usize = 7;
pub const CHAR: usize = 8;
pub const PAGE_WORDS: usize = 320;
pub const HEAD_MIN: usize = 8;
pub const HEAD_CLASSES: usize = 8;
pub const TAIL_CLASSES: usize = 16;
pub const NO_TAG: u8 = u8::MAX;
const NEXT: usize = CHAR + 1;
const GAP: usize = NEXT + 8;

// Contexts sharing the same symbol type can be mapped to the same
// physical rANS table. The map itself costs one byte per context.
pub const DIRECT: usize = GAP + 18;
pub const SHAPE: usize = DIRECT;
pub const FREQUENCY: usize = SHAPE + 6 * 5 * HEAD_CLASSES * 2;
pub const TAG: usize = FREQUENCY + 4 * 8 * 6;
pub const CONTEXTS: usize = TAG + 1 + 3 * 4 * HEAD_CLASSES * TAIL_CLASSES;
pub const SHAPE_MODELS: usize = 24;
pub const FREQUENCY_MODELS: usize = 16;
pub const TAG_MODELS: usize = 64;
pub const MODELS: usize = DIRECT + SHAPE_MODELS + FREQUENCY_MODELS + TAG_MODELS;

pub fn frequency(len: usize, tag: u8, unigram: u32, count: usize) -> usize {
    // Single-character frequency is a proxy for the frequency of
    // longer words beginning with the same character.
    let bucket = if len == 0 {
        (count.ilog2() as usize / 2).min(5)
    } else {
        ((unigram + 1).ilog2() as usize / 4).min(5)
    };
    FREQUENCY + (len.min(3) * 8 + usize::from(tag.min(7))) * 6 + bucket
}

pub fn shape(previous_len: usize, previous_tag: u8, head: u8, shared: bool) -> usize {
    let class = match previous_tag {
        0 => 0,
        1 => 1,
        2 => 2,
        3 | 4 => 3,
        _ => 4,
    };
    let length = if previous_len == 0 {
        usize::from(previous_tag == NO_TAG)
    } else {
        previous_len.min(4) + 1
    };
    SHAPE + ((length * 5 + class) * HEAD_CLASSES + usize::from(head)) * 2 + usize::from(shared)
}

pub fn gap(same: usize, count: usize, prev: u16, predicted: usize) -> usize {
    if same > 0 {
        // The next gap is usually small inside the list of predictions.
        let rank = prev as usize;
        GAP + if rank >= predicted {
            usize::from(rank - predicted >= 512)
        } else {
            2 + ((predicted - rank).ilog2() as usize / 2).min(3)
        }
    } else {
        let bucket = match prev {
            0..128 => 0,
            128..512 => 1,
            512..1024 => 2,
            1024..2048 => 3,
            _ => 4,
        };
        GAP + 6 + (count.ilog2() as usize + 4 - bucket).clamp(2, 13) - 2
    }
}

// POS distributions depend on the first character, last character,
// word length and preceding tag. The packer merges similar distributions.
pub fn pos(len: usize, previous_tag: u8, head: u8, tail: u8) -> usize {
    if len == 0 {
        return CONTEXTS - 1;
    }
    let prior = match previous_tag {
        0 => 0,
        1 => 1,
        3 | 4 => 2,
        _ => 3,
    };
    let pair = usize::from(head) * TAIL_CLASSES + usize::from(tail);
    TAG + (pair * 3 + len.min(3) - 1) * 4 + prior
}

pub fn successor_model(n: usize) -> usize {
    NEXT + ((n + 1).ilog2() as usize).min(7)
}

pub fn successor(row: &[u16], rank: u16) -> u16 {
    match row.get(rank as usize) {
        Some(&value) => value,
        None => rank - row.len() as u16,
    }
}
