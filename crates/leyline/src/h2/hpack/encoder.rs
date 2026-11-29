use std::hash::BuildHasher;
use std::sync::Arc;

use foldhash::HashMap;

use super::huffman;
use super::integer;
use super::table::{self, DynamicTable};
use crate::header_str::HeaderStr;
use crate::wire::{HeaderBlock, RequestHeaders};

struct CachedTail {
    block: Arc<HeaderBlock>,
    mutations: u64,
    bytes: Vec<u8>,
}

struct CachedRequest {
    method: HeaderStr,
    url: Arc<url::Url>,
    block: Arc<HeaderBlock>,
    mutations: u64,
    header_list_size: usize,
    bytes: Vec<u8>,
}

const EXTRA_NAME_CACHE_SLOTS: usize = 4;
type ExtraNameEntry = (Box<str>, Box<[u8]>);

#[derive(Default)]
pub struct Encoder {
    dynamic: DynamicTable,
    pending_size_update: Option<(usize, usize)>,
    entries: HashMap<u64, u64>,
    names: HashMap<u64, u64>,
    block: Vec<u8>,
    slots: Vec<Option<Hit>>,
    cached_tail: Option<CachedTail>,
    cached_request: Option<CachedRequest>,
    extra_names: [Option<ExtraNameEntry>; EXTRA_NAME_CACHE_SLOTS],
}

#[derive(Clone, Copy)]
enum Hit {
    Static(usize),
    Dynamic(u64),
}

impl Encoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_max_table_size(&mut self, size: usize) {
        self.dynamic.set_max_size(size);
        record_size_update(&mut self.pending_size_update, size);
    }

    #[cfg(any(test, feature = "bench-internals"))]
    pub fn encode_header_block(&mut self, headers: &[(&str, &str)]) -> Vec<u8> {
        self.encode_block(headers.iter().copied()).to_vec()
    }

    #[cfg(any(test, feature = "bench-internals"))]
    pub fn encode_block<'a>(&mut self, headers: impl Iterator<Item = (&'a str, &'a str)>) -> &[u8] {
        let mut dst = std::mem::take(&mut self.block);
        dst.clear();

        self.write_size_updates(&mut dst);

        for (slot, (name, value)) in headers.enumerate() {
            self.encode_slot(slot, name, value, &mut dst);
        }

        self.block = dst;
        &self.block
    }

    pub(crate) fn try_cached_request(
        &self,
        method: &HeaderStr,
        url: &Arc<url::Url>,
        headers: &RequestHeaders,
        max_list_size: usize,
    ) -> Option<&[u8]> {
        if self.pending_size_update.is_some() {
            return None;
        }
        let shared = headers.shared_block()?;
        let cached = self.cached_request.as_ref()?;
        if cached.mutations == self.dynamic.mutations()
            && cached.header_list_size <= max_list_size
            && Arc::ptr_eq(&cached.block, shared)
            && cached.method.as_str() == method.as_str()
            && (Arc::ptr_eq(&cached.url, url) || cached.url.as_str() == url.as_str())
        {
            return Some(&cached.bytes);
        }
        None
    }

    pub(crate) fn dynamic_mutations(&self) -> u64 {
        self.dynamic.mutations()
    }

    pub(crate) fn cache_last_request(
        &mut self,
        method: &HeaderStr,
        url: &Arc<url::Url>,
        headers: &RequestHeaders,
        header_list_size: usize,
    ) {
        if let Some(shared) = headers.shared_block() {
            self.cached_request = Some(CachedRequest {
                method: method.clone(),
                url: Arc::clone(url),
                block: Arc::clone(shared),
                mutations: self.dynamic.mutations(),
                header_list_size,
                bytes: self.block.clone(),
            });
        }
    }

    pub(crate) fn encode_request(
        &mut self,
        pseudo: &[(&str, &str)],
        headers: &RequestHeaders,
        extra: &crate::core::headers::HeaderList,
    ) -> &[u8] {
        let mut dst = std::mem::take(&mut self.block);
        dst.clear();
        dst.reserve(pseudo.len() + headers.len() + extra.len());

        self.write_size_updates(&mut dst);

        for (slot, &(name, value)) in pseudo.iter().enumerate() {
            if name == ":method" && value == "GET" {
                dst.push(0x82);
            } else if name == ":scheme" && value == "https" {
                dst.push(0x87);
            } else if name == ":path" && value != "/" && value != "/index.html" {
                dst.push(0x04);
                encode_string(value, &mut dst);
            } else {
                self.encode_slot(slot, name, value, &mut dst);
            }
        }

        if let Some(shared) = headers.shared_block()
            && let Some(tail) = &self.cached_tail
            && Arc::ptr_eq(&tail.block, shared)
            && tail.mutations == self.dynamic.mutations()
        {
            dst.extend_from_slice(&tail.bytes);
        } else {
            let tail_start = dst.len();
            let before_mutations = self.dynamic.mutations();
            let base = pseudo.len();
            for (i, (name, value)) in headers.iter().enumerate() {
                self.encode_slot(base + i, name.as_ref(), value.as_ref(), &mut dst);
            }
            if let Some(shared) = headers.shared_block()
                && self.dynamic.mutations() == before_mutations
            {
                self.cached_tail = Some(CachedTail {
                    block: Arc::clone(shared),
                    mutations: before_mutations,
                    bytes: dst[tail_start..].to_vec(),
                });
            }
        }

        for (name, value) in extra.iter() {
            let n = name.as_str();
            let v = value.as_bytes();
            self.encode_extra_name(n, &mut dst);
            encode_bytes(v, &mut dst);
        }

        self.block = dst;
        &self.block
    }

    #[inline]
    fn encode_extra_name(&mut self, name: &str, dst: &mut Vec<u8>) {
        if let Some((cached, wire)) = self.extra_names[0].as_ref()
            && cached.as_ref() == name
        {
            dst.extend_from_slice(wire);
            return;
        }
        for i in 1..EXTRA_NAME_CACHE_SLOTS {
            if let Some((cached, _)) = self.extra_names[i].as_ref()
                && cached.as_ref() == name
            {
                self.extra_names[..=i].rotate_right(1);
                if let Some((_, wire)) = self.extra_names[0].as_ref() {
                    dst.extend_from_slice(wire);
                }
                return;
            }
        }
        let start = dst.len();
        let prefix = if crate::util::sensitive_header(name) {
            0x10
        } else {
            0x00
        };
        if let Some((idx, _)) = table::find_static(name, "") {
            integer::encode(idx, 4, prefix, dst);
        } else {
            dst.push(prefix);
            encode_string(name, dst);
        }
        let wire = Box::<[u8]>::from(&dst[start..]);
        self.extra_names.rotate_right(1);
        self.extra_names[0] = Some((Box::<str>::from(name), wire));
    }

    #[inline]
    fn write_size_updates(&mut self, dst: &mut Vec<u8>) {
        if let Some((min, latest)) = self.pending_size_update.take() {
            if min < latest {
                integer::encode(min, 5, 0x20, dst);
            }
            integer::encode(latest, 5, 0x20, dst);
        }
    }

    #[inline]
    fn encode_slot(&mut self, slot: usize, name: &str, value: &str, dst: &mut Vec<u8>) {
        let remembered = self.slots.get(slot).copied().flatten();
        if let Some(index) = remembered.and_then(|hit| self.indexed(hit, name, value)) {
            if index < 127 {
                dst.push(0x80 | index as u8);
            } else {
                integer::encode(index, 7, 0x80, dst);
            }
            return;
        }
        let hit = self.encode_header(name, value, dst);
        if slot >= self.slots.len() {
            self.slots.resize(slot + 1, None);
        }
        self.slots[slot] = hit;
    }

    fn indexed(&self, hit: Hit, name: &str, value: &str) -> Option<usize> {
        match hit {
            Hit::Static(index) => {
                let &(n, v) = table::STATIC_TABLE.get(index)?;
                (n == name && v == value).then_some(index)
            }
            Hit::Dynamic(at) => {
                let i = self.dynamic.position(at)?;
                let (n, v) = self.dynamic.get(i)?;
                (n == name.as_bytes() && v == value.as_bytes())
                    .then_some(table::STATIC_TABLE.len() + i)
            }
        }
    }

    fn encode_header(&mut self, name: &str, value: &str, dst: &mut Vec<u8>) -> Option<Hit> {
        let lowered;
        let name: &str = if crate::util::has_ascii_uppercase(name) {
            lowered = name.to_ascii_lowercase();
            &lowered
        } else {
            name
        };

        if crate::util::sensitive_header(name) {
            if let Some((index, _exact)) = table::find_static(name, value) {
                integer::encode(index, 4, 0x10, dst);
                encode_string(value, dst);
            } else {
                dst.push(0x10);
                encode_string(name, dst);
                encode_string(value, dst);
            }
            return None;
        }

        let matched = table::find_static(name, value);
        if let Some((index, true)) = matched {
            integer::encode(index, 7, 0x80, dst);
            return Some(Hit::Static(index));
        }

        let dyn_offset = table::STATIC_TABLE.len();
        let entry_key = self.entries.hasher().hash_one((name, value));
        let found = self.entries.get(&entry_key).copied().and_then(|at| {
            let i = self.dynamic.position(at)?;
            let (n, v) = self.dynamic.get(i)?;
            (n == name.as_bytes() && v == value.as_bytes()).then_some((i, at))
        });
        if let Some((i, at)) = found {
            integer::encode(dyn_offset + i, 7, 0x80, dst);
            return Some(Hit::Dynamic(at));
        }
        let name_key = self.names.hasher().hash_one(name);
        let name_index = matched.map(|(index, _)| index).or_else(|| {
            let at = *self.names.get(&name_key)?;
            let i = self.dynamic.position(at)?;
            let (n, _) = self.dynamic.get(i)?;
            (n == name.as_bytes()).then_some(dyn_offset + i)
        });
        let at = self.dynamic.inserted();
        self.entries.insert(entry_key, at);
        self.names.insert(name_key, at);
        self.forget_evicted();
        if let Some(index) = name_index {
            self.encode_literal_indexed_name(index, value, dst);
        } else {
            self.encode_literal_new_name(name, value, dst);
        }
        Some(Hit::Dynamic(at))
    }

    fn forget_evicted(&mut self) {
        let live = self.dynamic.len() + 1;
        if self.entries.len() <= 4 * live + 64 {
            return;
        }
        let first = self.dynamic.inserted().saturating_sub(live as u64);
        self.entries.retain(|_, at| *at >= first);
        self.names.retain(|_, at| *at >= first);
    }

    fn encode_literal_indexed_name(&mut self, name_index: usize, value: &str, dst: &mut Vec<u8>) {
        integer::encode(name_index, 6, 0x40, dst);
        encode_string(value, dst);
        let value_bytes = value.as_bytes();
        let name_valid = table::entry(name_index, &self.dynamic).is_some_and(|(_, _, nv, _)| nv);
        let valid = crate::wire::is_valid_h2_field_with(name_valid, value_bytes);
        self.dynamic
            .insert_indexed_name(name_index, value_bytes, name_valid, valid);
    }

    fn encode_literal_new_name(&mut self, name: &str, value: &str, dst: &mut Vec<u8>) {
        dst.push(0x40);
        encode_string(name, dst);
        encode_string(value, dst);
        let name_bytes = name.as_bytes();
        let value_bytes = value.as_bytes();
        let name_valid = crate::wire::is_valid_h2_name(name_bytes);
        let valid = crate::wire::is_valid_h2_field_with(name_valid, value_bytes);
        self.dynamic
            .insert_slices(name_bytes, value_bytes, name_valid, valid);
    }
}

fn encode_string(s: &str, dst: &mut Vec<u8>) {
    encode_bytes(s.as_bytes(), dst);
}

fn encode_bytes(bytes: &[u8], dst: &mut Vec<u8>) {
    if bytes.len() < 127 {
        let len_pos = dst.len();
        dst.reserve(bytes.len() + 1);
        dst.push(0);
        if let Some(huff_len) = huffman::encode_if_shorter(bytes, dst) {
            dst[len_pos] = 0x80 | huff_len as u8;
        } else {
            dst[len_pos] = bytes.len() as u8;
            dst.extend_from_slice(bytes);
        }
        return;
    }
    let huff_len = huffman::encoded_len(bytes);

    if huff_len < bytes.len() {
        integer::encode(huff_len, 7, 0x80, dst);
        huffman::encode_with_len(bytes, huff_len, dst);
    } else {
        integer::encode(bytes.len(), 7, 0x00, dst);
        dst.extend_from_slice(bytes);
    }
}

fn record_size_update(pending: &mut Option<(usize, usize)>, size: usize) {
    *pending = Some(match *pending {
        Some((min, _)) => (min.min(size), size),
        None => (size, size),
    });
}

#[cfg(test)]
mod tests;

#[cfg(kani)]
#[path = "encoder_proofs.rs"]
mod proofs;
