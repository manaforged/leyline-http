use std::collections::VecDeque;

#[cfg(test)]
use bytes::Bytes;

use crate::h2::frame::DEFAULT_HEADER_TABLE_SIZE;

pub(crate) const ENTRY_OVERHEAD: usize = 32;

pub static STATIC_TABLE: &[(&str, &str)] = &[
    ("", ""),
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

pub type EntryRef<'a> = (&'a [u8], &'a [u8], bool, bool);

#[derive(Clone, Copy)]
struct Entry {
    name_off: usize,
    name_len: usize,
    val_off: usize,
    val_len: usize,
    name_valid: bool,
    valid: bool,
}

impl Entry {
    #[inline]
    fn size(&self) -> usize {
        self.name_len + self.val_len + ENTRY_OVERHEAD
    }

    #[inline]
    fn name<'a>(&self, arena: &'a [u8]) -> &'a [u8] {
        &arena[self.name_off..self.name_off + self.name_len]
    }

    #[inline]
    fn value<'a>(&self, arena: &'a [u8]) -> &'a [u8] {
        &arena[self.val_off..self.val_off + self.val_len]
    }
}

pub struct DynamicTable {
    entries: VecDeque<Entry>,
    arena: Vec<u8>,
    size: usize,
    max_size: usize,
    inserted: u64,
    mutations: u64,
}

impl DynamicTable {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            arena: Vec::new(),
            size: 0,
            max_size: DEFAULT_HEADER_TABLE_SIZE as usize,
            inserted: 0,
            mutations: 0,
        }
    }

    pub fn set_max_size(&mut self, max_size: usize) {
        if self.max_size != max_size {
            self.max_size = max_size;
            self.mutations = self.mutations.wrapping_add(1);
            self.evict();
        }
    }

    pub fn max_size(&self) -> usize {
        self.max_size
    }

    #[inline]
    fn clear_live(&mut self) {
        self.entries.clear();
        self.arena.clear();
        self.size = 0;
    }

    #[inline]
    fn finish_insert(&mut self, entry: Entry, entry_size: usize) {
        self.entries.push_front(entry);
        self.size += entry_size;
        self.evict();
        self.maybe_compact();
    }

    pub fn clear_oversized(&mut self) {
        self.inserted += 1;
        self.mutations = self.mutations.wrapping_add(1);
        self.clear_live();
    }

    #[cfg(test)]
    pub fn insert(&mut self, name: Bytes, value: Bytes) {
        let name_valid = crate::wire::is_valid_h2_name(&name);
        let valid = crate::wire::is_valid_h2_field_with(name_valid, &value);
        self.insert_slices(&name, &value, name_valid, valid);
    }

    pub fn insert_slices(&mut self, name: &[u8], value: &[u8], name_valid: bool, valid: bool) {
        let entry_size = name.len() + value.len() + ENTRY_OVERHEAD;
        self.inserted += 1;
        self.mutations = self.mutations.wrapping_add(1);

        if entry_size > self.max_size {
            self.clear_live();
            return;
        }

        let name_off = self.arena.len();
        self.arena.extend_from_slice(name);
        let val_off = self.arena.len();
        self.arena.extend_from_slice(value);
        let entry = Entry {
            name_off,
            name_len: name.len(),
            val_off,
            val_len: value.len(),
            name_valid,
            valid,
        };
        self.finish_insert(entry, entry_size);
    }

    pub fn insert_indexed_name(
        &mut self,
        name_index: usize,
        value: &[u8],
        name_valid: bool,
        valid: bool,
    ) {
        if let Some((static_name, _)) = STATIC_TABLE.get(name_index) {
            self.insert_slices(static_name.as_bytes(), value, name_valid, valid);
            return;
        }
        let Some(&old) = self.entries.get(name_index - STATIC_TABLE.len()) else {
            self.insert_slices(b"", value, name_valid, valid);
            return;
        };
        let entry_size = old.name_len + value.len() + ENTRY_OVERHEAD;
        self.inserted += 1;
        self.mutations = self.mutations.wrapping_add(1);

        if entry_size > self.max_size {
            self.clear_live();
            return;
        }

        let name_off = self.arena.len();
        self.arena
            .extend_from_within(old.name_off..old.name_off + old.name_len);
        let val_off = self.arena.len();
        self.arena.extend_from_slice(value);
        let entry = Entry {
            name_off,
            name_len: old.name_len,
            val_off,
            val_len: value.len(),
            name_valid,
            valid,
        };
        self.finish_insert(entry, entry_size);
    }

    pub fn get(&self, index: usize) -> Option<(&[u8], &[u8])> {
        self.entries
            .get(index)
            .map(|e| (e.name(&self.arena), e.value(&self.arena)))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn inserted(&self) -> u64 {
        self.inserted
    }

    pub fn mutations(&self) -> u64 {
        self.mutations
    }

    pub fn position(&self, insertion: u64) -> Option<usize> {
        let age = usize::try_from(self.inserted.checked_sub(insertion)?.checked_sub(1)?).ok()?;
        (age < self.entries.len()).then_some(age)
    }

    fn evict(&mut self) {
        while self.size > self.max_size {
            if let Some(old) = self.entries.pop_back() {
                self.size -= old.size();
                self.mutations = self.mutations.wrapping_add(1);
            } else {
                break;
            }
        }
        if self.entries.is_empty() {
            self.arena.clear();
        }
    }

    #[inline]
    fn maybe_compact(&mut self) {
        let limit = self
            .max_size
            .max(DEFAULT_HEADER_TABLE_SIZE as usize)
            .saturating_mul(4);
        if self.arena.len() > limit {
            self.compact();
        }
    }

    #[cold]
    fn compact(&mut self) {
        let mut next = Vec::with_capacity(self.size.max(256));
        for entry in &mut self.entries {
            let new_name_off = next.len();
            next.extend_from_slice(&self.arena[entry.name_off..entry.name_off + entry.name_len]);
            let new_val_off = next.len();
            next.extend_from_slice(&self.arena[entry.val_off..entry.val_off + entry.val_len]);
            entry.name_off = new_name_off;
            entry.val_off = new_val_off;
        }
        self.arena = next;
    }
}

impl Default for DynamicTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
pub fn lookup(index: usize, dynamic: &DynamicTable) -> Option<(Bytes, Bytes)> {
    if index < STATIC_TABLE.len() {
        let (name, value) = STATIC_TABLE[index];
        Some((
            Bytes::from_static(name.as_bytes()),
            Bytes::from_static(value.as_bytes()),
        ))
    } else {
        let dyn_index = index - STATIC_TABLE.len();
        dynamic.entries.get(dyn_index).map(|e| {
            (
                Bytes::copy_from_slice(e.name(&dynamic.arena)),
                Bytes::copy_from_slice(e.value(&dynamic.arena)),
            )
        })
    }
}

#[inline]
pub(super) fn is_valid_static_index(index: usize) -> bool {
    index >= 15
}

pub fn entry(index: usize, dynamic: &DynamicTable) -> Option<EntryRef<'_>> {
    match STATIC_TABLE.get(index) {
        Some((name, value)) => {
            let valid = is_valid_static_index(index);
            Some((name.as_bytes(), value.as_bytes(), valid, valid))
        }
        None => dynamic.entries.get(index - STATIC_TABLE.len()).map(|e| {
            (
                e.name(&dynamic.arena),
                e.value(&dynamic.arena),
                e.name_valid,
                e.valid,
            )
        }),
    }
}

fn span(name: &str) -> Option<(usize, usize)> {
    let found = match name.len() {
        3 => match name {
            "age" => (21, 1),
            "via" => (60, 1),
            _ => return None,
        },
        4 => match name {
            "date" => (33, 1),
            "etag" => (34, 1),
            "from" => (37, 1),
            "host" => (38, 1),
            "link" => (45, 1),
            "vary" => (59, 1),
            _ => return None,
        },
        5 => match name {
            ":path" => (4, 2),
            "allow" => (22, 1),
            "range" => (50, 1),
            _ => return None,
        },
        6 => match name {
            "accept" => (19, 1),
            "cookie" => (32, 1),
            "expect" => (35, 1),
            "server" => (54, 1),
            _ => return None,
        },
        7 => match name {
            ":method" => (2, 2),
            ":scheme" => (6, 2),
            ":status" => (8, 7),
            "expires" => (36, 1),
            "referer" => (51, 1),
            "refresh" => (52, 1),
            _ => return None,
        },
        8 => match name {
            "if-match" => (39, 1),
            "if-range" => (42, 1),
            "location" => (46, 1),
            _ => return None,
        },
        10 => match name {
            ":authority" => (1, 1),
            "set-cookie" => (55, 1),
            "user-agent" => (58, 1),
            _ => return None,
        },
        11 => match name {
            "retry-after" => (53, 1),
            _ => return None,
        },
        12 => match name {
            "content-type" => (31, 1),
            "max-forwards" => (47, 1),
            _ => return None,
        },
        13 => match name {
            "accept-ranges" => (18, 1),
            "authorization" => (23, 1),
            "cache-control" => (24, 1),
            "content-range" => (30, 1),
            "if-none-match" => (41, 1),
            "last-modified" => (44, 1),
            _ => return None,
        },
        14 => match name {
            "accept-charset" => (15, 1),
            "content-length" => (28, 1),
            _ => return None,
        },
        15 => match name {
            "accept-encoding" => (16, 1),
            "accept-language" => (17, 1),
            _ => return None,
        },
        16 => match name {
            "content-encoding" => (26, 1),
            "content-language" => (27, 1),
            "content-location" => (29, 1),
            "www-authenticate" => (61, 1),
            _ => return None,
        },
        17 => match name {
            "if-modified-since" => (40, 1),
            "transfer-encoding" => (57, 1),
            _ => return None,
        },
        18 => match name {
            "proxy-authenticate" => (48, 1),
            _ => return None,
        },
        19 => match name {
            "content-disposition" => (25, 1),
            "if-unmodified-since" => (43, 1),
            "proxy-authorization" => (49, 1),
            _ => return None,
        },
        25 => match name {
            "strict-transport-security" => (56, 1),
            _ => return None,
        },
        27 => match name {
            "access-control-allow-origin" => (20, 1),
            _ => return None,
        },
        _ => return None,
    };
    Some(found)
}

pub fn find_static(name: &str, value: &str) -> Option<(usize, bool)> {
    let (first, count) = span(name)?;
    for i in first..first + count {
        if let Some(&(_, v)) = STATIC_TABLE.get(i)
            && v == value
        {
            return Some((i, true));
        }
    }
    Some((first, false))
}

#[cfg(test)]
mod tests;
