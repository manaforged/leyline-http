mod code;

use code::HUFFMAN_TABLE;

pub fn encode(src: &[u8], dst: &mut Vec<u8>) {
    let mut bits: u64 = 0;
    let mut bits_left: u8 = 0;

    for &byte in src {
        let (code, len) = HUFFMAN_TABLE[byte as usize];
        bits = (bits << len) | code as u64;
        bits_left += len;

        while bits_left >= 8 {
            bits_left -= 8;
            dst.push((bits >> bits_left) as u8);
        }
    }

    if bits_left > 0 {
        let pad = 8 - bits_left;
        bits = (bits << pad) | ((1u64 << pad) - 1);
        dst.push(bits as u8);
    }
}

const SHORTEST_CODE_BITS: usize = 5;

#[cfg(test)]
pub fn decode(src: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut dst = Vec::with_capacity(src.len() * 8 / SHORTEST_CODE_BITS + 1);
    decode_into(src, &mut dst)?;
    Ok(dst)
}

pub fn decode_into(src: &[u8], dst: &mut Vec<u8>) -> Result<(), &'static str> {
    let table = decode_table();
    dst.clear();
    let needed = src.len() * 8 / SHORTEST_CODE_BITS + 1;
    if dst.capacity() < needed {
        dst.reserve(needed - dst.len());
    }
    let mut acc: u64 = 0;
    let mut acc_bits: u8 = 0;
    let mut i = 0;

    while i < src.len() {
        while i < src.len() && acc_bits <= 56 {
            acc = (acc << 8) | src[i] as u64;
            acc_bits += 8;
            i += 1;
        }
        while acc_bits >= 12 {
            let top12 = ((acc >> (acc_bits - 12)) & 0xfff) as usize;
            let f = table.fast12[top12];
            if f.len != 0 {
                dst.push(f.sym as u8);
                acc_bits -= f.len;
                acc &= (1u64 << acc_bits) - 1;
            } else if let Some((symbol, bits_consumed)) = decode_symbol_long(table, acc, acc_bits) {
                if symbol == 256 {
                    return Err("EOS symbol in Huffman stream");
                }
                dst.push(symbol as u8);
                acc_bits -= bits_consumed;
                acc &= (1u64 << acc_bits) - 1;
            } else {
                break;
            }
        }
        if i == src.len() {
            while (5..12).contains(&acc_bits) {
                let pad = 12 - acc_bits;
                let top12 = (((acc << pad) | ((1u64 << pad) - 1)) & 0xfff) as usize;
                let f = table.fast12[top12];
                if f.len != 0 && f.len <= acc_bits {
                    dst.push(f.sym as u8);
                    acc_bits -= f.len;
                    acc &= (1u64 << acc_bits) - 1;
                } else {
                    break;
                }
            }
        }
    }

    if acc_bits > 7 {
        return Err("Huffman padding exceeds 7 bits");
    }
    if acc_bits > 0 {
        let mask = (1u64 << acc_bits) - 1;
        if acc & mask != mask {
            return Err("Huffman padding is not all 1s");
        }
    }

    Ok(())
}

#[derive(Clone, Copy)]
struct FastEntry {
    sym: u16,
    len: u8,
}

struct DecodeTable {
    by_length: [Vec<(u32, u16)>; 26],
    fast12: Box<[FastEntry; 4096]>,
}

impl DecodeTable {
    fn new() -> Self {
        let mut by_length: [Vec<(u32, u16)>; 26] = Default::default();
        for (sym, &(code, len)) in HUFFMAN_TABLE.iter().enumerate() {
            if (5..=30).contains(&len) {
                by_length[(len - 5) as usize].push((code, sym as u16));
            }
        }
        for bucket in &mut by_length {
            bucket.sort_unstable_by_key(|&(code, _)| code);
        }
        let empty = FastEntry { sym: 0, len: 0 };
        let mut table = Self {
            by_length,
            fast12: Box::new([empty; 4096]),
        };
        for v in 0..4096usize {
            table.fast12[v] = (5u8..=12)
                .find_map(|len| {
                    let candidate = (v as u32) >> (12 - len);
                    table
                        .lookup(candidate, len)
                        .map(|sym| FastEntry { sym, len })
                })
                .unwrap_or(empty);
        }
        table
    }

    fn lookup(&self, code: u32, len: u8) -> Option<u16> {
        if !(5..=30).contains(&len) {
            return None;
        }
        let bucket = &self.by_length[(len - 5) as usize];
        bucket
            .binary_search_by_key(&code, |&(c, _)| c)
            .ok()
            .map(|idx| bucket[idx].1)
    }
}

fn decode_table() -> &'static DecodeTable {
    use std::sync::LazyLock;
    static TABLE: LazyLock<DecodeTable> = LazyLock::new(DecodeTable::new);
    &TABLE
}

#[inline]
fn decode_symbol_long(table: &DecodeTable, acc: u64, acc_bits: u8) -> Option<(u16, u8)> {
    let max_len = acc_bits.min(30);
    for len in 13..=max_len {
        let shift = acc_bits - len;
        let candidate = (acc >> shift) as u32;
        if let Some(symbol) = table.lookup(candidate, len) {
            return Some((symbol, len));
        }
    }
    None
}

pub fn encoded_len(src: &[u8]) -> usize {
    let total_bits: usize = src
        .iter()
        .map(|&b| HUFFMAN_TABLE[b as usize].1 as usize)
        .sum();
    total_bits.div_ceil(8)
}

#[cfg(test)]
#[path = "huffman/rfc_tests.rs"]
mod rfc_tests;
#[cfg(test)]
mod tests;
