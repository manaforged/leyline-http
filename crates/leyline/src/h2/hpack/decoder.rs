use bytes::{Bytes, BytesMut};
use http::{HeaderName, HeaderValue};

use super::huffman;
use super::integer;
use super::table::{self, DynamicTable, Typed};
use crate::h2::frame::DEFAULT_HEADER_TABLE_SIZE;

type Indexed<'a> = (
    &'a [u8],
    &'a [u8],
    Option<(&'a HeaderName, &'a HeaderValue)>,
    usize,
);

const MAX_TABLE_SIZE_UPDATES: u8 = 2;
const VALUE_SLAB_SIZE: usize = 4 * 1024;

pub struct Decoder {
    dynamic: DynamicTable,
    max_table_size: usize,
    max_header_list_size: usize,
    name_scratch: Vec<u8>,
    value_scratch: Vec<u8>,
    value_slab: BytesMut,
}

#[cfg(any(test, feature = "bench-internals"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub name: Bytes,
    pub value: Bytes,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            dynamic: DynamicTable::new(),
            max_table_size: DEFAULT_HEADER_TABLE_SIZE as usize,
            max_header_list_size: crate::wire::DEFAULT_MAX_HEADER_LIST_BYTES,
            name_scratch: Vec::new(),
            value_scratch: Vec::new(),
            value_slab: BytesMut::new(),
        }
    }

    pub fn set_max_table_size(&mut self, size: usize) {
        self.max_table_size = size;
        self.dynamic.set_max_size(size);
    }

    pub fn set_max_header_list_size(&mut self, size: usize) {
        self.max_header_list_size = size;
    }

    pub(crate) fn max_header_list_size(&self) -> usize {
        self.max_header_list_size
    }

    pub(crate) fn dynamic_mutations(&self) -> u64 {
        self.dynamic.mutations()
    }

    #[cfg(any(test, feature = "bench-internals"))]
    pub fn decode_header_block(&mut self, src: &[u8]) -> Result<Vec<Header>, String> {
        let mut headers = Vec::new();
        self.decode_block(src, |name, value, _| {
            headers.push(Header {
                name: Bytes::copy_from_slice(name),
                value: Bytes::copy_from_slice(value),
            });
        })?;
        Ok(headers)
    }

    pub fn decode_block(
        &mut self,
        src: &[u8],
        mut each: impl FnMut(&[u8], &[u8], Typed),
    ) -> Result<(), String> {
        let mut total_size = 0usize;
        let mut pos = 0;
        let mut size_updates_left = MAX_TABLE_SIZE_UPDATES;

        while pos < src.len() {
            let byte = src[pos];
            if byte & 0xE0 == 0x20 {
                pos += self.decode_table_size_update(src, pos, &mut size_updates_left)?;
                continue;
            }
            size_updates_left = 0;
            if byte & 0x80 != 0 {
                let (name, value, typed, consumed) = self.decode_indexed(src, pos)?;
                pos += consumed;
                self.account(&mut total_size, name.len() + value.len())?;
                each(name, value, typed.map(|(n, v)| (n.clone(), v.clone())));
                continue;
            }
            let (prefix, mask, add_to_table) = match byte {
                b if b & 0xC0 == 0x40 => (6, 0x3F, true),
                b if b & 0xE0 == 0x00 => (4, 0x0F, false),
                _ => return Err(format!("unexpected byte {byte:#04x} at position {pos}")),
            };
            let consumed = self.decode_literal(
                src,
                pos,
                prefix,
                mask,
                add_to_table,
                &mut total_size,
                &mut each,
            )?;
            pos += consumed;
        }
        Ok(())
    }

    #[inline]
    fn decode_indexed(&self, src: &[u8], pos: usize) -> Result<Indexed<'_>, String> {
        let (index, consumed) =
            integer::decode(src[pos], 7, &src[pos + 1..]).map_err(|e| e.to_string())?;
        if index == 0 {
            return Err("HPACK index 0 is invalid".into());
        }
        let (name, value, typed) =
            table::entry(index, &self.dynamic).ok_or_else(|| format!("invalid index {index}"))?;
        Ok((name, value, typed, 1 + consumed))
    }

    fn account(&self, total_size: &mut usize, len: usize) -> Result<(), String> {
        *total_size += len + table::ENTRY_OVERHEAD;
        if *total_size > self.max_header_list_size {
            return Err(format!(
                "decoded header list size {} exceeds max {}",
                total_size, self.max_header_list_size
            ));
        }
        Ok(())
    }

    fn decode_table_size_update(
        &mut self,
        src: &[u8],
        pos: usize,
        updates_left: &mut u8,
    ) -> Result<usize, String> {
        if *updates_left == 0 {
            return Err(format!(
                "dynamic table size update at position {pos} not allowed (RFC 7541 §4.2)"
            ));
        }
        *updates_left -= 1;
        let (new_size, consumed) =
            integer::decode(src[pos], 5, &src[pos + 1..]).map_err(|e| e.to_string())?;
        if new_size > self.max_table_size {
            return Err(format!(
                "dynamic table size update {new_size} exceeds max {}",
                self.max_table_size
            ));
        }
        self.dynamic.set_max_size(new_size);
        Ok(1 + consumed)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal literal header decode passes parser cursor and callback"
    )]
    fn decode_literal(
        &mut self,
        src: &[u8],
        pos: usize,
        prefix_bits: u8,
        mask: u8,
        add_to_table: bool,
        total_size: &mut usize,
        each: &mut impl FnMut(&[u8], &[u8], Typed),
    ) -> Result<usize, String> {
        let byte = src[pos];
        let mut offset = pos + 1;

        let (name_index, consumed) =
            integer::decode(byte & mask, prefix_bits, &src[offset..]).map_err(|e| e.to_string())?;
        offset += consumed;

        let (name_slice, typed_name): (&[u8], Option<http::HeaderName>) = if name_index == 0 {
            let (s, consumed) = decode_string_into(&src[offset..], &mut self.name_scratch)?;
            offset += consumed;
            let typed = parse_name(s);
            (s, typed)
        } else {
            let (n, _, entry_typed) = table::entry(name_index, &self.dynamic)
                .ok_or_else(|| format!("invalid name index {name_index}"))?;
            let typed = match entry_typed {
                Some((typed, _)) => Some(typed.clone()),
                None => parse_name(n),
            };
            (n, typed)
        };

        let (value_slice, consumed) = decode_string_into(&src[offset..], &mut self.value_scratch)?;
        offset += consumed;

        let total_add = name_slice.len() + value_slice.len();
        let valid = if typed_name.is_some() {
            !name_slice.iter().any(u8::is_ascii_uppercase)
                && crate::wire::is_valid_h2_value(value_slice)
        } else {
            crate::wire::is_valid_h2_field(name_slice, value_slice)
        };
        if *total_size + total_add + table::ENTRY_OVERHEAD > self.max_header_list_size {
            *total_size += total_add + table::ENTRY_OVERHEAD;
            return Err(format!(
                "decoded header list size {} exceeds max {}",
                total_size, self.max_header_list_size
            ));
        }
        *total_size += total_add + table::ENTRY_OVERHEAD;
        let typed = valid.then_some(typed_name).flatten().and_then(|name| {
            let value_bytes = alloc_from_slab(&mut self.value_slab, value_slice);
            HeaderValue::from_maybe_shared(value_bytes)
                .ok()
                .map(|value| (name, value))
        });
        if !add_to_table {
            each(name_slice, value_slice, typed);
            return Ok(offset - pos);
        }

        match typed {
            Some((name, value)) => {
                let table_name = name.clone();
                let table_value = value.clone();
                each(name_slice, value_slice, Some((name, value)));
                self.dynamic.insert_typed_pair(table_name, table_value);
            }
            None => {
                let name = Bytes::copy_from_slice(name_slice);
                let value = Bytes::copy_from_slice(value_slice);
                each(name_slice, value_slice, None);
                self.dynamic.insert(name, value);
            }
        }

        Ok(offset - pos)
    }
}

#[inline]
fn alloc_from_slab(slab: &mut BytesMut, value_slice: &[u8]) -> Bytes {
    if slab.capacity() - slab.len() < value_slice.len() {
        let cap = value_slice.len().max(VALUE_SLAB_SIZE);
        if !slab.try_reclaim(cap) {
            *slab = BytesMut::with_capacity(cap);
        }
    }
    slab.extend_from_slice(value_slice);
    slab.split_to(value_slice.len()).freeze()
}

fn parse_name(name: &[u8]) -> Option<http::HeaderName> {
    if name.starts_with(b":") {
        return None;
    }
    http::HeaderName::from_bytes(name).ok()
}

fn decode_string_into<'a>(
    src: &'a [u8],
    scratch: &'a mut Vec<u8>,
) -> Result<(&'a [u8], usize), String> {
    if src.is_empty() {
        return Err("unexpected end of string".into());
    }

    let huffman_encoded = src[0] & 0x80 != 0;
    let (length, consumed) = integer::decode(src[0], 7, &src[1..]).map_err(|e| e.to_string())?;
    let start = 1 + consumed;
    let end = start + length;

    if end > src.len() {
        return Err(format!("string length {length} exceeds remaining data"));
    }

    let raw = &src[start..end];

    let value = if huffman_encoded {
        huffman::decode_into(raw, scratch).map_err(|e| e.to_string())?;
        scratch.as_slice()
    } else {
        raw
    };

    Ok((value, end))
}

#[cfg(test)]
fn decode_string(src: &[u8]) -> Result<(std::borrow::Cow<'_, [u8]>, usize), String> {
    let mut scratch = Vec::new();
    let (slice, consumed) = decode_string_into(src, &mut scratch)?;
    Ok((std::borrow::Cow::Owned(slice.to_vec()), consumed))
}

#[cfg(test)]
mod tests;
