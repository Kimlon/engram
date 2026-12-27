//! Regenerate the lossless model from the little-endian POS2 image built by
//! jieba-rs 0.12.1 (MIT, see LICENSE). Use its Cargo OUT_DIR/posseg.bin.
//! cargo run --locked --example pack_pos -- /path/to/out/posseg.bin /tmp/pos.bin
//! Compare with src/tokenizer/pos.bin. The packer is not part of the release.
#[path = "model/pack.rs"]
mod pack;
use sha2::{Digest, Sha256};
use std::{env, fs};

fn main() {
    let args: Vec<_> = env::args_os().collect();
    assert_eq!(args.len(), 3, "usage: pack_pos posseg.bin pos.bin");
    let input = fs::read(&args[1]).unwrap();
    assert_eq!(
        hex::encode(Sha256::digest(&input)),
        "bc65257e23ac6516e7bcdaf8823894373d4022bcc61f90630e9bfa7c2ad1c0a6"
    );
    let mut data = &input[..];
    let mut take = |n| data.split_off(..n).unwrap();
    let u32s = |buf: &[u8]| {
        buf.as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_le_bytes(*b))
            .collect::<Vec<_>>()
    };
    assert_eq!(u32s(take(16)), [8872, 89132, 169, 0x504f5332]);
    let scores = u32s(take((256 + 32768) * 4));
    let emits = u32s(take(89132 * 4));
    let rows = u32s(take(8872 * 4));
    let chars = take(65536 * 2);
    let states = take(89132);
    let tags = take(169);
    assert_eq!(data, [0; 3]);

    let mut out = tags.to_vec();

    let mut row = 0;
    let mut present = vec![0; 65536 / 8];
    for (cp, &bytes) in chars.as_chunks::<2>().0.iter().enumerate() {
        let ri = u16::from_le_bytes(bytes);
        if ri != 0 {
            row += 1;
            assert_eq!(row, ri);
            present[cp / 8] |= 1 << (cp % 8);
        }
    }
    assert_eq!(row, 8870);
    out.extend(present);

    // Encode row boundaries in the final state. This image has 146 states
    // inside a row and 92 possible final states, together fitting one byte.
    let mut codes = vec![0usize; states.len()];
    for &end in &rows[2..] {
        codes[end as usize - 1] = 256;
    }
    let mut used = [false; 512];
    for (code, &state) in codes.iter_mut().zip(states) {
        *code += usize::from(state);
        used[*code] = true;
    }
    let mut lookup = [0; 512];
    let mut table = [0; 256];
    let mut count = 0;
    for (symbol, active) in used.into_iter().enumerate() {
        if active {
            table[count] = symbol as u8;
            lookup[symbol] = u8::try_from(count).unwrap();
            count += 1;
        }
    }
    out.push(u8::try_from(used[..256].iter().filter(|&&v| v).count()).unwrap());
    out.extend(table);
    out.extend(codes.into_iter().map(|c| lookup[c]));

    // One table per emission state, one per predecessor state for transitions,
    // and one for initial scores. Preserve the sparse matrix's original order.
    let mut groups = vec![vec![]; 256 + 256 + 1];
    for (&state, &value) in states.iter().zip(&emits) {
        groups[usize::from(state)].push(value);
    }
    let mut present = vec![0u8; scores.len() / 8];
    let mut valid = Vec::new();
    for (i, value) in scores.into_iter().enumerate() {
        if value == (-1e20_f32).to_bits() {
            continue;
        }
        present[i / 8] |= 1 << (i % 8);
        let group = if i < 256 {
            512
        } else {
            let class = (i - 256) / (64 * 128);
            let first = if matches!(class, 0 | 3) { 128 } else { 0 };
            256 + first + i % 128
        };
        groups[group].push(value);
        valid.push((group, value));
    }
    pack::tables(&mut out, &mut groups, false);
    out.extend(present);
    for (group, value) in valid {
        out.push(u8::try_from(pack::rank(&groups[group], value)).unwrap());
    }
    // Keep ranks in state order within each character. Adjacent values
    // for the same character often have similar frequencies.
    let indices = states
        .iter()
        .zip(emits)
        .map(|(&state, value)| pack::rank(&groups[usize::from(state)], value));
    pack::ranks(&mut out, indices);
    let packed = zstd::bulk::compress(&out, 17).unwrap();
    assert_eq!(zstd::bulk::decompress(&packed, out.len()).unwrap(), out);
    println!("{} -> {} -> {}", input.len(), out.len(), packed.len());
    let mut file = fs::File::create_new(&args[2]).unwrap();
    std::io::Write::write_all(&mut file, &packed).unwrap();
}
