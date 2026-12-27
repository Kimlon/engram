//! Offline encoder for the lossless HMM and POS probability tables.
#[path = "../../src/tokenizer/probability.rs"]
mod probability;

use probability::{log_count, predict, SHORT};

fn varint(out: &mut Vec<u8>, mut v: u32) {
    while v >= 128 {
        out.push(v as u8 | 128);
        v >>= 7;
    }
    out.push(v as u8);
}

// The source scores are negative log probabilities. Convert their magnitude
// to Q27 bits, ignoring the upstream finite "impossible" sentinel for this
// estimate only. Exact residuals below preserve even non-logarithmic values.
fn magnitude(v: u32) -> u32 {
    if v == (-1e20_f32).to_bits() || v == 0 {
        return 0;
    }
    let exponent = (v >> 23) & 255;
    let significand = v & 0x7f_ffff | (1 << 23);
    if exponent >= 123 {
        significand << (exponent - 123)
    } else {
        significand.checked_shr(123 - exponent).unwrap_or(0)
    }
}

// Pick a nearby frequency by comparing integer predictions. The frequency
// need not be exact. Every remaining difference is encoded separately.
fn count(base: u32, bits: u32) -> u32 {
    let (mut lo, mut hi) = (1_u32, 1 << 24);
    while lo < hi {
        let mid = lo.midpoint(hi);
        if predict(base, mid, false) > bits {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo > 1
        && predict(base, lo - 1, false).abs_diff(bits) < predict(base, lo, false).abs_diff(bits)
    {
        lo - 1
    } else {
        lo
    }
}

// Start with the rarest observed value. If the group has no unit-count
// entry, a larger scale can greatly shorten the residual stream.
fn fit(group: &[u32], six_decimals: bool) -> (u32, Vec<u32>) {
    if group.is_empty() {
        return (0, Vec::new());
    }
    let estimate = group.iter().copied().map(magnitude).max().unwrap();
    let trial = |scale| {
        let estimate = estimate + log_count(scale);
        let counts: Vec<_> = group.iter().map(|&v| count(estimate, v)).collect();
        let mut offsets: Vec<_> = group
            .iter()
            .zip(&counts)
            .map(|(&v, &k)| magnitude(v) + log_count(k))
            .collect();
        offsets.sort_unstable();
        let median = offsets[(offsets.len() - 1) / 2].midpoint(offsets[offsets.len() / 2]);
        // Search nearby Q27 offsets for more exact predictions.
        let base = (median.saturating_sub(128)..=median + 128)
            .step_by(4)
            .min_by_key(|&value| {
                let misses = group
                    .iter()
                    .zip(&counts)
                    .filter(|&(&bits, &k)| predict(value, k, six_decimals) != bits)
                    .count();
                (misses, median.abs_diff(value))
            })
            .unwrap();
        (base, counts)
    };
    let first = trial(1);
    let large = group
        .iter()
        .zip(&first.1)
        .filter(|&(&bits, &k)| predict(first.0, k, six_decimals).abs_diff(bits) > 16)
        .count();
    if large * 8 <= group.len() {
        return first;
    }
    // Estimate compressed cost with bit lengths. Favor exact predictions
    // because a run of zero differences compresses especially well.
    std::iter::once(first)
        .chain((2..=64).map(trial))
        .min_by_key(|(base, counts)| {
            let width = |v: u32| u32::BITS - v.leading_zeros();
            let mut prev = 0;
            let mut bits = 0;
            for (&value, &k) in group.iter().zip(counts) {
                let error = predict(*base, k, six_decimals).abs_diff(value);
                bits += width(k - prev) + 2 * width(error);
                prev = k;
            }
            bits
        })
        .unwrap()
}

pub(super) fn tables(out: &mut Vec<u8>, groups: &mut [Vec<u32>], six_decimals: bool) {
    let start = out.len();
    let mut bases = Vec::new();
    let mut steps = Vec::new();
    let mut errors = Vec::new();
    for group in groups.iter_mut() {
        group.sort_unstable_by(|a, b| b.cmp(a));
        group.dedup();
        out.extend(u16::try_from(group.len()).unwrap().to_le_bytes());
        let (base, counts) = fit(group, six_decimals);
        bases.extend(base.to_le_bytes());
        let mut prev = 0;
        for (&bits, k) in group.iter().zip(counts) {
            varint(&mut steps, k - prev);
            prev = k;
            let error = bits.wrapping_sub(predict(base, k, six_decimals)) as i32;
            varint(&mut errors, ((error << 1) ^ (error >> 31)) as u32);
        }
    }
    out.extend(bases);
    out.extend(steps);
    out.extend(errors);

    let mut input = &out[start..];
    let mut offsets = vec![0; groups.len()];
    let decoded = probability::decode(&mut input, &mut offsets, six_decimals);
    assert!(input.is_empty());
    for (group, offset) in groups.iter().zip(offsets) {
        assert_eq!(&decoded[offset..offset + group.len()], group);
    }
}

pub(super) fn rank(table: &[u32], value: u32) -> usize {
    table.binary_search_by(|v| value.cmp(v)).unwrap()
}

pub(super) fn ranks(out: &mut Vec<u8>, indices: impl Iterator<Item = usize>) {
    let start = out.len();
    let indices: Vec<_> = indices.collect();
    let mut extra = Vec::new();
    for &index in &indices {
        if index < SHORT {
            out.push(index as u8);
        } else {
            let n = index - SHORT;
            out.push((SHORT + n % (256 - SHORT)) as u8);
            extra.push(u8::try_from(n / (256 - SHORT)).unwrap());
        }
    }
    out.extend(extra);
    out.push(0);
    let mut reader = probability::Ranks::new(&out[start..], indices.len());
    for rank in indices {
        assert_eq!(reader.read(), rank);
    }
    reader.finish();
}
