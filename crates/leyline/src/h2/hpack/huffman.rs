mod code;

use code::HUFFMAN_TABLE;

#[cfg(any(test, kani))]
pub fn encode(src: &[u8], dst: &mut Vec<u8>) {
    encode_with_len(src, encoded_len(src), dst);
}

#[inline]
fn flush_tail(mut bits: u64, mut bits_left: u8, dst: &mut Vec<u8>) {
    while bits_left >= 8 {
        bits_left -= 8;
        dst.push((bits >> bits_left) as u8);
    }

    if bits_left > 0 {
        let pad = 8 - bits_left;
        bits = (bits << pad) | ((1u64 << pad) - 1);
        dst.push(bits as u8);
    }
}

pub fn encode_if_shorter(src: &[u8], dst: &mut Vec<u8>) -> Option<usize> {
    let start = dst.len();
    let limit = src.len();
    let mut bits: u64 = 0;
    let mut bits_left: u8 = 0;

    for &byte in src {
        let (code, len) = HUFFMAN_TABLE[byte as usize];
        bits = (bits << len) | code as u64;
        bits_left += len;

        if bits_left >= 32 {
            if dst.len() - start + 4 >= limit {
                dst.truncate(start);
                return None;
            }
            bits_left -= 32;
            dst.extend_from_slice(&((bits >> bits_left) as u32).to_be_bytes());
        }
    }

    let rem_bytes = usize::from(bits_left).div_ceil(8);
    if dst.len() - start + rem_bytes >= limit {
        dst.truncate(start);
        return None;
    }

    flush_tail(bits, bits_left, dst);
    Some(dst.len() - start)
}

pub fn encode_with_len(src: &[u8], huff_len: usize, dst: &mut Vec<u8>) {
    dst.reserve(huff_len);
    let mut bits: u64 = 0;
    let mut bits_left: u8 = 0;

    for &byte in src {
        let (code, len) = HUFFMAN_TABLE[byte as usize];
        bits = (bits << len) | code as u64;
        bits_left += len;

        if bits_left >= 32 {
            bits_left -= 32;
            dst.extend_from_slice(&((bits >> bits_left) as u32).to_be_bytes());
        }
    }

    flush_tail(bits, bits_left, dst);
}

const SHORTEST_CODE_BITS: usize = 5;

#[cfg(test)]
pub fn decode(src: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut dst = Vec::with_capacity(src.len() * 8 / SHORTEST_CODE_BITS + 1);
    decode_into(src, &mut dst)?;
    Ok(dst)
}

#[inline]
fn refill_word(acc: u64, acc_bits: u8, word: u64) -> (u64, u8, usize) {
    if acc_bits == 0 {
        (word, 64, 8)
    } else {
        let loaded_bits = (64 - acc_bits) & !7;
        let drop_bits = 64 - loaded_bits;
        let next = acc | ((word >> drop_bits) << (drop_bits - acc_bits));
        (next, acc_bits + loaded_bits, (loaded_bits >> 3) as usize)
    }
}

pub fn decode_into(src: &[u8], dst: &mut Vec<u8>) -> Result<(), &'static str> {
    let table = decode_table();
    dst.clear();
    let needed = src.len() * 8 / SHORTEST_CODE_BITS + 1;
    if dst.capacity() < needed {
        dst.reserve(needed);
    }
    let mut acc: u64 = 0;
    let mut acc_bits: u8 = 0;
    let mut i = 0;

    while i < src.len() {
        if acc_bits <= 56 && i + 8 <= src.len() {
            let word = u64::from_be_bytes([
                src[i],
                src[i + 1],
                src[i + 2],
                src[i + 3],
                src[i + 4],
                src[i + 5],
                src[i + 6],
                src[i + 7],
            ]);
            let (next_acc, next_bits, consumed) = refill_word(acc, acc_bits, word);
            acc = next_acc;
            acc_bits = next_bits;
            i += consumed;
        } else {
            while i < src.len() && acc_bits <= 56 {
                acc |= (src[i] as u64) << (56 - acc_bits);
                acc_bits += 8;
                i += 1;
            }
        }
        while acc_bits >= 12 {
            let top12 = (acc >> 52) as usize;
            let f = table.fast12[top12];
            if f.total > f.len0 {
                dst.extend_from_slice(&[f.sym0, f.sym1]);
                acc <<= f.total;
                acc_bits -= f.total;
            } else if f.len0 != 0 {
                dst.push(f.sym0);
                acc <<= f.len0;
                acc_bits -= f.len0;
            } else if let Some((symbol, bits_consumed)) = decode_symbol_long(table, acc, acc_bits) {
                if symbol == 256 {
                    return Err("EOS symbol in Huffman stream");
                }
                dst.push(symbol as u8);
                acc <<= bits_consumed;
                acc_bits -= bits_consumed;
            } else {
                break;
            }
        }
        if i == src.len() {
            while (5..12).contains(&acc_bits) {
                let top12 = ((acc >> 52) | ((1u64 << (12 - acc_bits)) - 1)) as usize;
                let f = table.fast12[top12];
                if f.len0 != 0 && f.len0 <= acc_bits {
                    dst.push(f.sym0);
                    acc <<= f.len0;
                    acc_bits -= f.len0;
                } else {
                    break;
                }
            }
        }
    }

    if acc_bits > 7 {
        return Err("Huffman padding exceeds 7 bits");
    }
    if acc_bits > 0 && acc != (!0u64 << (64 - acc_bits)) {
        return Err("Huffman padding is not all 1s");
    }

    Ok(())
}

#[derive(Clone, Copy)]
struct FastEntry {
    sym0: u8,
    sym1: u8,
    len0: u8,
    total: u8,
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
        let empty = FastEntry {
            sym0: 0,
            sym1: 0,
            len0: 0,
            total: 0,
        };
        let mut table = Self {
            by_length,
            fast12: Box::new([empty; 4096]),
        };
        for v in 0..4096usize {
            let first = (5u8..=12).find_map(|len0| {
                let candidate = (v as u32) >> (12 - len0);
                table.lookup(candidate, len0).map(|sym0| (sym0 as u8, len0))
            });
            table.fast12[v] = match first {
                Some((sym0, len0)) => {
                    let rem_bits = 12 - len0;
                    let second = (rem_bits >= 5).then(|| {
                        let rem = (v as u32) & ((1u32 << rem_bits) - 1);
                        (5u8..=rem_bits).find_map(|len1| {
                            let candidate = rem >> (rem_bits - len1);
                            table.lookup(candidate, len1).map(|sym1| (sym1 as u8, len1))
                        })
                    });
                    match second.flatten() {
                        Some((sym1, len1)) => FastEntry {
                            sym0,
                            sym1,
                            len0,
                            total: len0 + len1,
                        },
                        None => FastEntry {
                            sym0,
                            sym1: 0,
                            len0,
                            total: len0,
                        },
                    }
                }
                None => empty,
            };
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
        let candidate = (acc >> (64 - len)) as u32;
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

#[cfg(kani)]
#[path = "huffman_proofs.rs"]
mod proofs;
#[cfg(test)]
#[path = "huffman/rfc_tests.rs"]
mod rfc_tests;
#[cfg(test)]
mod tests;
