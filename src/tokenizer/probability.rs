//! Lossless probability tables shared by POS and HMM. A fixed-point log
//! predicts groups of similar f32 bits. The stored integer residual always
//! corrects the prediction before any value is used, including sentinels.

// Compile a small fixed-point table of ln(1 + i/128), in Q27. The series
// expands 2 * atanh(x) at 0 <= x <= 1/3. No platform math is involved.
const TABLE: [u32; 129] = {
    let mut table = [0; 129];
    let mut i = 0;
    while i <= 128 {
        let x = ((i as u64) << 30) / (256 + i as u64);
        let square = (x * x) >> 30;
        let mut sum = 0;
        let mut j = 7;
        while j > 0 {
            sum = ((sum * square) >> 30) + (1_u64 << 30) / (2 * j - 1);
            j -= 1;
        }
        table[i] = ((x * sum + (1 << 31)) >> 32) as u32;
        i += 1;
    }
    table
};

// Split k into a power of two and a mantissa in [1, 2). Interpolate
// between the neighboring table entries with a quadratic correction.
pub(super) fn log_count(k: u32) -> u32 {
    const LN_2: u32 = 93_032_640; // round(ln(2) * 2^27)
    let p = k.ilog2();
    let n = k << (31 - p);
    let i = ((n >> 24) - 128) as usize;
    let a = TABLE[i];
    let slope = u64::from(TABLE[i + 1] - a);
    let x = u64::from(n & 0xff_ffff);
    let curvature = (slope * slope + (1 << 27)) >> 28;
    let bend = (curvature * x * ((1 << 24) - x)) >> 24;
    p * LN_2 + a + ((slope * x + bend + (1 << 23)) >> 24) as u32
}

pub(super) fn predict(base: u32, k: u32, six_decimals: bool) -> u32 {
    let q = base.saturating_sub(log_count(k));
    // The upstream HMM emissions have six decimal places.
    let q = if six_decimals {
        let micros = (u64::from(q) * 1_000_000 + (1 << 26)) >> 27;
        (((micros << 27) + 500_000) / 1_000_000) as u32
    } else {
        q
    };
    if q == 0 {
        return 0;
    }
    // Convert -q / 2^27 to binary32 bits. Round the normalized mantissa
    // to nearest, ties to even. Carry into the exponent is intentional.
    let shift = q.leading_zeros();
    let n = u64::from(q << shift);
    let mantissa = ((n + 127 + ((n >> 8) & 1)) >> 8) as u32;
    0x8000_0000 + ((130 - shift) << 23) + mantissa
}

#[inline(always)]
fn varint(bytes: &mut &[u8]) -> u32 {
    let first = *bytes.split_off_first().unwrap();
    if first < 128 {
        return u32::from(first);
    }
    let mut value = u32::from(first & 127);
    for offset in [7, 14, 21, 28] {
        let b = bytes.split_off_first().unwrap();
        value |= u32::from(b & 127) << offset;
        if *b < 128 {
            break;
        }
    }
    value
}

// The embedded stream contains little-endian group headers, then all count
// increments and all signed corrections. Ranks within a group start at zero.
pub(super) fn decode(bytes: &mut &[u8], offsets: &mut [usize], six_decimals: bool) -> Vec<u32> {
    let sizes = bytes
        .split_off(..2 * offsets.len())
        .unwrap()
        .as_chunks::<2>()
        .0;
    let bases = bytes
        .split_off(..4 * offsets.len())
        .unwrap()
        .as_chunks::<4>()
        .0;
    let mut values = Vec::with_capacity(
        sizes
            .iter()
            .map(|n| usize::from(u16::from_le_bytes(*n)))
            .sum(),
    );
    for ((offset, size), base) in offsets.iter_mut().zip(sizes).zip(bases) {
        *offset = values.len();
        let mut k = 0;
        let base = u32::from_le_bytes(*base);
        for _ in 0..u16::from_le_bytes(*size) {
            k += varint(bytes);
            values.push(predict(base, k, six_decimals));
        }
    }
    for bits in &mut values {
        let code = varint(bytes);
        // Undo ZigZag and add the exact signed difference modulo 2^32.
        let delta = (code >> 1) ^ 0_u32.wrapping_sub(code & 1);
        *bits = bits.wrapping_add(delta);
    }
    values
}

// Codes below SHORT are the rank itself. Larger codes select a remainder,
// with the quotient in a separate stream. A final zero byte lets short
// ranks read the same position after the last quotient has been consumed.
pub(super) const SHORT: usize = 230;

pub(super) struct Ranks<'a> {
    codes: &'a [u8],
    extra: &'a [u8],
    pos: usize,
    cursor: usize,
}

impl<'a> Ranks<'a> {
    pub(super) fn new(bytes: &'a [u8], count: usize) -> Self {
        let (codes, extra) = bytes.split_at(count);
        Self {
            codes,
            extra,
            pos: 0,
            cursor: 0,
        }
    }
    #[inline(always)]
    pub(super) fn read(&mut self) -> usize {
        let code = usize::from(self.codes[self.pos]);
        self.pos += 1;
        let wide = usize::from(code >= SHORT);
        let rank = code + wide * (256 - SHORT) * usize::from(self.extra[self.cursor]);
        self.cursor += wide;
        rank
    }
    pub(super) fn finish(self) {
        assert_eq!(self.pos, self.codes.len());
        assert_eq!(&self.extra[self.cursor..], [0]);
    }
}
