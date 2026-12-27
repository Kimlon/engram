//! Recreate the embedded HMM from jieba-macros 0.12.1 (MIT).
//! cargo run --locked --example pack_hmm -- /tmp/hmm.bin
#[path = "model/pack.rs"]
mod pack;
use std::{env, fs};

const MIN_FLOAT: f32 = -1e20;
jieba_macros::generate_hmm_f32_data!();

fn main() {
    let args: Vec<_> = env::args_os().collect();
    assert_eq!(args.len(), 2, "usage: pack_hmm hmm.bin");
    assert_eq!((HMM_HAN_MIN, HMM_HAN_MAX), ('\u{4e00}', '\u{9fd5}'));
    let mut packed = Vec::new();
    for row in std::iter::once(&INITIAL_PROBS).chain(&TRANS_PROBS) {
        for &v in row {
            packed.extend(v.to_le_bytes());
        }
    }
    // Begin and end share a distribution. Keep the two other tables distinct.
    let mut groups = [Vec::new(), Vec::new(), Vec::new()];
    let mut present = vec![0u8; EMIT_TABLE.0.len().div_ceil(16) * 8];
    for (i, &v) in EMIT_TABLE.0.iter().flatten().enumerate() {
        if v.to_bits() != MIN_FLOAT.to_bits() {
            present[i / 8] |= 1 << (i % 8);
            groups[(i % 4).saturating_sub(1)].push(v.to_bits());
        }
    }
    pack::tables(&mut packed, &mut groups, true);
    packed.extend(present);
    let indices = EMIT_TABLE
        .0
        .iter()
        .flatten()
        .enumerate()
        .filter(|(_, v)| v.to_bits() != MIN_FLOAT.to_bits())
        .map(|(i, v)| pack::rank(&groups[(i % 4).saturating_sub(1)], v.to_bits()));
    pack::ranks(&mut packed, indices);
    let out = zstd::bulk::compress(&packed, 15).unwrap();
    assert_eq!(zstd::bulk::decompress(&out, packed.len()).unwrap(), packed);
    println!("raw {}, packed {}", packed.len(), out.len());
    let mut file = fs::File::create_new(&args[1]).unwrap();
    std::io::Write::write_all(&mut file, &out).unwrap();
}
