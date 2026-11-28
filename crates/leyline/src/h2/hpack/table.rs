use std::collections::VecDeque;
use std::sync::LazyLock;

use bytes::Bytes;
use http::{HeaderName, HeaderValue};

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

pub type Typed = Option<(HeaderName, HeaderValue)>;
pub type TypedRef<'a> = Option<(&'a HeaderName, &'a HeaderValue)>;
pub type EntryRef<'a> = (&'a [u8], &'a [u8], TypedRef<'a>);

static STATIC_TYPED: LazyLock<Vec<Typed>> = LazyLock::new(|| {
    STATIC_TABLE
        .iter()
        .map(|&(name, value)| {
            (!name.is_empty() && !name.starts_with(':')).then(|| {
                (
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            })
        })
        .collect()
});

enum Entry {
    Typed {
        name: HeaderName,
        value: HeaderValue,
    },
    Raw {
        name: Bytes,
        value: Bytes,
    },
}

impl Entry {
    #[inline]
    fn name(&self) -> &[u8] {
        match self {
            Self::Typed { name, .. } => name.as_str().as_bytes(),
            Self::Raw { name, .. } => name,
        }
    }

    #[inline]
    fn value(&self) -> &[u8] {
        match self {
            Self::Typed { value, .. } => value.as_bytes(),
            Self::Raw { value, .. } => value,
        }
    }

    #[inline]
    fn size(&self) -> usize {
        self.name().len() + self.value().len() + ENTRY_OVERHEAD
    }

    #[inline]
    fn typed(&self) -> Option<(&HeaderName, &HeaderValue)> {
        match self {
            Self::Typed { name, value } => Some((name, value)),
            Self::Raw { .. } => None,
        }
    }
}

pub struct DynamicTable {
    entries: VecDeque<Entry>,
    size: usize,
    max_size: usize,
    inserted: u64,
    mutations: u64,
}

impl DynamicTable {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            size: 0,
            max_size: DEFAULT_HEADER_TABLE_SIZE as usize,
            inserted: 0,
            mutations: 0,
        }
    }

    pub fn set_max_size(&mut self, max_size: usize) {
        self.max_size = max_size;
        self.evict();
    }

    pub fn insert(&mut self, name: Bytes, value: Bytes) {
        self.push_entry(Entry::Raw { name, value });
    }

    pub fn insert_typed_pair(&mut self, name: HeaderName, value: HeaderValue) {
        self.push_entry(Entry::Typed { name, value });
    }

    fn push_entry(&mut self, entry: Entry) {
        let entry_size = entry.size();
        self.inserted += 1;
        self.mutations = self.mutations.wrapping_add(1);

        if entry_size > self.max_size {
            self.entries.clear();
            self.size = 0;
            return;
        }

        self.entries.push_front(entry);
        self.size += entry_size;
        self.evict();
    }

    pub fn get(&self, index: usize) -> Option<(&[u8], &[u8])> {
        self.entries.get(index).map(|e| (e.name(), e.value()))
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
    }
}

impl Default for DynamicTable {
    fn default() -> Self {
        Self::new()
    }
}

pub fn lookup(index: usize, dynamic: &DynamicTable) -> Option<(Bytes, Bytes)> {
    if index < STATIC_TABLE.len() {
        let (name, value) = STATIC_TABLE[index];
        Some((
            Bytes::from_static(name.as_bytes()),
            Bytes::from_static(value.as_bytes()),
        ))
    } else {
        let dyn_index = index - STATIC_TABLE.len();
        dynamic.entries.get(dyn_index).map(|e| match e {
            Entry::Raw { name, value } => (name.clone(), value.clone()),
            Entry::Typed { name, value } => (
                Bytes::copy_from_slice(name.as_str().as_bytes()),
                Bytes::copy_from_slice(value.as_bytes()),
            ),
        })
    }
}

pub fn entry(index: usize, dynamic: &DynamicTable) -> Option<EntryRef<'_>> {
    match STATIC_TABLE.get(index) {
        Some((name, value)) => Some((
            name.as_bytes(),
            value.as_bytes(),
            STATIC_TYPED[index].as_ref().map(|(n, v)| (n, v)),
        )),
        None => dynamic
            .entries
            .get(index - STATIC_TABLE.len())
            .map(|e| (e.name(), e.value(), e.typed())),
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
