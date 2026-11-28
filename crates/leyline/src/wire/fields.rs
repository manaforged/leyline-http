use std::fmt;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue};

use super::h1::{find_values, parse_head};
use crate::util::has_token;

/// Header facts the request path reads without a header map.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(crate) cookies: bool,
    pub(crate) hsts: bool,
    pub(crate) alt_svc: bool,
    pub(crate) encoded: bool,
    pub(crate) cf_mitigated: bool,
    pub(crate) close: bool,
    pub(crate) keep_alive: bool,
}

/// A response field whose presence alone sets one `Seen` flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fact {
    Cookies,
    Hsts,
    AltSvc,
    Encoded,
    CfMitigated,
}

impl Fact {
    #[inline]
    pub(crate) fn from_header(name: &HeaderName) -> Option<Self> {
        match name.as_str().len() {
            7 if *name == http::header::ALT_SVC => Some(Self::AltSvc),
            10 if *name == http::header::SET_COOKIE => Some(Self::Cookies),
            12 if name.as_str() == "cf-mitigated" => Some(Self::CfMitigated),
            16 if *name == http::header::CONTENT_ENCODING => Some(Self::Encoded),
            25 if *name == http::header::STRICT_TRANSPORT_SECURITY => Some(Self::Hsts),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn named(name: &[u8]) -> Option<Self> {
        match name.len() {
            7 if name.eq_ignore_ascii_case(b"alt-svc") => Some(Self::AltSvc),
            10 if name.eq_ignore_ascii_case(b"set-cookie") => Some(Self::Cookies),
            12 if name.eq_ignore_ascii_case(b"cf-mitigated") => Some(Self::CfMitigated),
            16 if name.eq_ignore_ascii_case(b"content-encoding") => Some(Self::Encoded),
            25 if name.eq_ignore_ascii_case(b"strict-transport-security") => Some(Self::Hsts),
            _ => None,
        }
    }
}

impl Seen {
    pub(crate) fn note_header(&mut self, name: &HeaderName) {
        if let Some(fact) = Fact::from_header(name) {
            self.note(fact);
        }
    }

    pub(crate) fn note(&mut self, fact: Fact) {
        match fact {
            Fact::Cookies => self.cookies = true,
            Fact::Hsts => self.hsts = true,
            Fact::AltSvc => self.alt_svc = true,
            Fact::Encoded => self.encoded = true,
            Fact::CfMitigated => self.cf_mitigated = true,
        }
    }

    pub(crate) fn note_connection(&mut self, value: &str) {
        self.close |= has_token(value, "close");
        self.keep_alive |= has_token(value, "keep-alive");
    }

    pub(crate) fn note_connection_bytes(&mut self, value: &[u8]) {
        if let Some(v) = text(value) {
            self.note_connection(v);
        }
    }

    fn of(map: &HeaderMap) -> Self {
        let mut seen = Self::default();
        let mut connection = false;
        for name in map.keys() {
            seen.note_header(name);
            connection |= name == http::header::CONNECTION;
        }
        if !connection {
            return seen;
        }
        for value in map.get_all(http::header::CONNECTION) {
            if let Ok(v) = value.to_str() {
                seen.note_connection(v);
            }
        }
        seen
    }
}

static EMPTY_HEADER_MAP: std::sync::LazyLock<HeaderMap> = std::sync::LazyLock::new(HeaderMap::new);

const HEADER_LIST_POOL_CAP: usize = 8;
const HEADER_LIST_MAX_RETAIN_CAP: usize = 32;

thread_local! {
    static HEADER_LIST_POOL: std::cell::RefCell<Vec<Vec<(HeaderName, HeaderValue)>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[derive(Default)]
pub(crate) struct HeaderList(Vec<(HeaderName, HeaderValue)>);

impl HeaderList {
    pub(crate) fn with_capacity(cap: usize) -> Self {
        let mut vec = HEADER_LIST_POOL
            .try_with(|pool| pool.borrow_mut().pop())
            .ok()
            .flatten()
            .unwrap_or_else(|| Vec::with_capacity(cap));
        if vec.capacity() < cap {
            vec.reserve(cap - vec.len());
        }
        Self(vec)
    }

    #[inline]
    pub(crate) fn push(&mut self, pair: (HeaderName, HeaderValue)) {
        self.0.push(pair);
    }

    pub(crate) fn into_vec(mut self) -> Vec<(HeaderName, HeaderValue)> {
        std::mem::take(&mut self.0)
    }
}

impl std::ops::Deref for HeaderList {
    type Target = [(HeaderName, HeaderValue)];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for HeaderList {
    fn drop(&mut self) {
        if self.0.capacity() == 0 || self.0.capacity() > HEADER_LIST_MAX_RETAIN_CAP {
            return;
        }
        let mut vec = std::mem::take(&mut self.0);
        vec.clear();
        HEADER_LIST_POOL
            .try_with(|pool| {
                if let Ok(mut pool) = pool.try_borrow_mut()
                    && pool.len() < HEADER_LIST_POOL_CAP
                {
                    pool.push(vec);
                }
            })
            .unwrap_or(());
    }
}

enum SharedSource {
    Pairs(Vec<(HeaderName, HeaderValue)>),
    Raw(Bytes),
}

pub(crate) struct SharedFields {
    source: SharedSource,
    seen: Seen,
    map: OnceLock<Box<HeaderMap>>,
}

impl SharedFields {
    pub(crate) fn from_raw(raw: &[u8], seen: Seen) -> Arc<Self> {
        Arc::new(Self {
            source: SharedSource::Raw(Bytes::copy_from_slice(raw)),
            seen,
            map: OnceLock::new(),
        })
    }

    #[inline]
    pub(crate) fn raw_bytes(&self) -> Option<&[u8]> {
        match &self.source {
            SharedSource::Raw(raw) => Some(raw),
            SharedSource::Pairs(_) => None,
        }
    }

    fn map(&self) -> &HeaderMap {
        self.map.get_or_init(|| {
            Box::new(match &self.source {
                SharedSource::Pairs(pairs) => pairs_to_map(
                    pairs.iter().map(|(n, v)| (n.clone(), v.clone())),
                    pairs.len(),
                ),
                SharedSource::Raw(raw) => build(raw),
            })
        })
    }
}

/// Response header fields, parsed into a map on first read.
pub struct Fields(Repr);

enum Repr {
    Empty,
    Map(Box<HeaderMap>),
    Raw {
        head: Bytes,
        seen: Seen,
        map: OnceLock<Box<HeaderMap>>,
    },
    List {
        pairs: HeaderList,
        seen: Seen,
        map: OnceLock<Box<HeaderMap>>,
    },
    Shared(Arc<SharedFields>),
}

impl Fields {
    pub(crate) fn raw(head: Bytes, seen: Seen) -> Self {
        Self(Repr::Raw {
            head,
            seen,
            map: OnceLock::new(),
        })
    }

    pub(crate) fn list(pairs: HeaderList, seen: Seen) -> Self {
        Self(Repr::List {
            pairs,
            seen,
            map: OnceLock::new(),
        })
    }

    pub(crate) fn shared(shared: Arc<SharedFields>) -> Self {
        Self(Repr::Shared(shared))
    }

    pub(crate) fn into_shared(self) -> Result<Arc<SharedFields>, Self> {
        match self.0 {
            Repr::List { pairs, seen, map } => Ok(Arc::new(SharedFields {
                source: SharedSource::Pairs(pairs.into_vec()),
                seen,
                map,
            })),
            Repr::Shared(shared) => Ok(shared),
            other => Err(Self(other)),
        }
    }

    /// Returns the fields as a header map, parsing them on the first call.
    pub fn map(&self) -> &HeaderMap {
        match &self.0 {
            Repr::Empty => &EMPTY_HEADER_MAP,
            Repr::Map(map) => map,
            Repr::Raw { head, map, .. } => map.get_or_init(|| Box::new(build(head))),
            Repr::List { pairs, map, .. } => map.get_or_init(|| {
                Box::new(pairs_to_map(
                    pairs.iter().map(|(n, v)| (n.clone(), v.clone())),
                    pairs.len(),
                ))
            }),
            Repr::Shared(shared) => shared.map(),
        }
    }

    /// Returns the fields as an owned header map.
    pub fn into_map(self) -> HeaderMap {
        match self.0 {
            Repr::Empty => HeaderMap::new(),
            Repr::Map(map) => *map,
            Repr::Raw { head, map, .. } => {
                map.into_inner().map_or_else(|| build(&head), |map| *map)
            }
            Repr::List { pairs, map, .. } => map.into_inner().map_or_else(
                || {
                    let pairs = pairs.into_vec();
                    let len = pairs.len();
                    pairs_to_map(pairs.into_iter(), len)
                },
                |map| *map,
            ),
            Repr::Shared(shared) => shared.map().clone(),
        }
    }

    /// Iterates over the fields in order.
    #[cfg(feature = "bench-internals")]
    pub fn iter(&self) -> http::header::Iter<'_, http::HeaderValue> {
        self.map().iter()
    }

    pub(crate) fn seen(&self) -> Seen {
        match &self.0 {
            Repr::Empty => Seen::default(),
            Repr::Map(map) => Seen::of(map),
            Repr::Raw { seen, .. } | Repr::List { seen, .. } => *seen,
            Repr::Shared(shared) => shared.seen,
        }
    }

    pub(crate) fn any_value(&self, name: &HeaderName, mut hit: impl FnMut(&[u8]) -> bool) -> bool {
        match &self.0 {
            Repr::Empty => false,
            Repr::Raw { head, map, .. } if map.get().is_none() => find_values(head, name, hit),
            Repr::List { pairs, map, .. } if map.get().is_none() => pairs
                .iter()
                .filter(|(k, _)| k == name)
                .any(|(_, v)| hit(v.as_bytes())),
            Repr::Shared(shared) if shared.map.get().is_none() => match &shared.source {
                SharedSource::Pairs(pairs) => pairs
                    .iter()
                    .filter(|(k, _)| k == name)
                    .any(|(_, v)| hit(v.as_bytes())),
                SharedSource::Raw(raw) => find_values(raw, name, hit),
            },
            _ => self.map().get_all(name).iter().any(|v| hit(v.as_bytes())),
        }
    }
}

fn pairs_to_map(
    pairs: impl Iterator<Item = (HeaderName, HeaderValue)>,
    capacity: usize,
) -> HeaderMap {
    let mut out = HeaderMap::with_capacity(capacity);
    for (name, value) in pairs {
        out.append(name, value);
    }
    out
}

fn build(head: &Bytes) -> HeaderMap {
    parse_head(head).map(|(_, map, _)| map).unwrap_or_default()
}

pub(crate) fn text(value: &[u8]) -> Option<&str> {
    value
        .iter()
        .all(|&b| b == b'\t' || (32..127).contains(&b))
        .then(|| std::str::from_utf8(value).ok())
        .flatten()
}

impl Default for Fields {
    fn default() -> Self {
        Self(Repr::Empty)
    }
}

impl From<HeaderMap> for Fields {
    fn from(map: HeaderMap) -> Self {
        if map.is_empty() {
            Self(Repr::Empty)
        } else {
            Self(Repr::Map(Box::new(map)))
        }
    }
}

impl fmt::Debug for Fields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.map(), f)
    }
}
