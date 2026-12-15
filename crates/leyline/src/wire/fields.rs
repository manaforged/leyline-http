use std::fmt;
use std::sync::{Arc, OnceLock};

use bytes::{Bytes, BytesMut};
use http::{HeaderMap, HeaderName, HeaderValue};

#[cfg(feature = "scrape")]
use super::h1::find_values;
use super::h1::{first_value, parse_head};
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
        Self::named_lower(name.as_str().as_bytes())
    }

    #[inline(always)]
    fn named_with(name: &[u8], eq: impl Fn(&[u8], &[u8]) -> bool) -> Option<Self> {
        match name.len() {
            7 if eq(name, b"alt-svc") => Some(Self::AltSvc),
            10 if eq(name, b"set-cookie") => Some(Self::Cookies),
            12 if eq(name, b"cf-mitigated") => Some(Self::CfMitigated),
            16 if eq(name, b"content-encoding") => Some(Self::Encoded),
            25 if eq(name, b"strict-transport-security") => Some(Self::Hsts),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn named_lower(name: &[u8]) -> Option<Self> {
        Self::named_with(name, |a, b| a == b)
    }

    #[inline]
    pub(crate) fn named(name: &[u8]) -> Option<Self> {
        Self::named_with(name, <[u8]>::eq_ignore_ascii_case)
    }
}

impl Seen {
    pub(crate) fn note_header(&mut self, name: &HeaderName) {
        if let Some(fact) = Fact::from_header(name) {
            self.note(fact);
        }
    }

    #[inline]
    pub(crate) fn note_lower(&mut self, name: &[u8]) {
        if let Some(fact) = Fact::named_lower(name) {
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

#[inline]
pub(crate) fn pack_field(dst: &mut BytesMut, name: &[u8], value: &[u8]) {
    let Ok(nlen) = u32::try_from(name.len()) else {
        return;
    };
    let Ok(vlen) = u32::try_from(value.len()) else {
        return;
    };
    let mut hdr = [0u8; 8];
    hdr[..4].copy_from_slice(&nlen.to_le_bytes());
    hdr[4..].copy_from_slice(&vlen.to_le_bytes());
    if let Some(need) = 8usize
        .checked_add(name.len())
        .and_then(|n| n.checked_add(value.len()))
        && dst.capacity() - dst.len() < need
    {
        dst.reserve(need);
    }
    dst.extend_from_slice(&hdr);
    dst.extend_from_slice(name);
    dst.extend_from_slice(value);
}

#[inline]
fn next_packed<'a>(data: &mut &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
    if data.len() < 8 {
        return None;
    }
    let nlen = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let vlen = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let rest = &data[8..];
    let total = nlen.checked_add(vlen)?;
    if rest.len() < total {
        return None;
    }
    let name = &rest[..nlen];
    let value = &rest[nlen..total];
    *data = &rest[total..];
    Some((name, value))
}

fn iter_packed(mut data: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    std::iter::from_fn(move || next_packed(&mut data))
}

fn build_packed(data: &[u8]) -> HeaderMap {
    let mut out = HeaderMap::with_capacity(12);
    for (name, value) in iter_packed(data) {
        if let (Ok(n), Ok(v)) = (HeaderName::from_bytes(name), HeaderValue::from_bytes(value))
            && out.try_append(n, v).is_err()
        {
            break;
        }
    }
    out
}

#[cfg(feature = "scrape")]
fn any_packed_value(data: &[u8], name: &HeaderName, mut hit: impl FnMut(&[u8]) -> bool) -> bool {
    let target = name.as_str().as_bytes();
    iter_packed(data)
        .filter(|(k, _)| *k == target)
        .any(|(_, v)| hit(v))
}

enum SharedSource {
    Packed(Bytes),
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
            SharedSource::Packed(_) => None,
        }
    }

    fn map(&self) -> &HeaderMap {
        self.map.get_or_init(|| {
            Box::new(match &self.source {
                SharedSource::Packed(data) => build_packed(data),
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
    Packed {
        data: Bytes,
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

    pub(crate) fn packed(data: Bytes, seen: Seen) -> Self {
        Self(Repr::Packed {
            data,
            seen,
            map: OnceLock::new(),
        })
    }

    pub(crate) fn shared(shared: Arc<SharedFields>) -> Self {
        Self(Repr::Shared(shared))
    }

    pub(crate) fn into_shared(self) -> Result<Arc<SharedFields>, Self> {
        match self.0 {
            Repr::Packed { data, seen, map } => Ok(Arc::new(SharedFields {
                source: SharedSource::Packed(Bytes::copy_from_slice(&data)),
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
            Repr::Packed { data, map, .. } => map.get_or_init(|| Box::new(build_packed(data))),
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
            Repr::Packed { data, map, .. } => map
                .into_inner()
                .map_or_else(|| build_packed(&data), |map| *map),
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
            Repr::Raw { seen, .. } | Repr::Packed { seen, .. } => *seen,
            Repr::Shared(shared) => shared.seen,
        }
    }

    #[inline]
    pub(crate) fn get_str(&self, name: &str) -> Option<&str> {
        let wanted = name.as_bytes();
        match &self.0 {
            Repr::Empty => None,
            Repr::Raw { head, map, .. } if map.get().is_none() => {
                first_value(head, wanted).and_then(text)
            }
            Repr::Packed { data, map, .. } if map.get().is_none() => {
                find_packed_value(data, name, wanted).and_then(text)
            }
            Repr::Shared(shared) if shared.map.get().is_none() => match &shared.source {
                SharedSource::Packed(data) => find_packed_value(data, name, wanted).and_then(text),
                SharedSource::Raw(raw) => first_value(raw, wanted).and_then(text),
            },
            _ => crate::util::header_str(self.map(), name),
        }
    }

    #[cfg(feature = "scrape")]
    pub(crate) fn any_value(&self, name: &HeaderName, mut hit: impl FnMut(&[u8]) -> bool) -> bool {
        match &self.0 {
            Repr::Empty => false,
            Repr::Raw { head, map, .. } if map.get().is_none() => find_values(head, name, hit),
            Repr::Packed { data, map, .. } if map.get().is_none() => {
                any_packed_value(data, name, hit)
            }
            Repr::Shared(shared) if shared.map.get().is_none() => match &shared.source {
                SharedSource::Packed(data) => any_packed_value(data, name, hit),
                SharedSource::Raw(raw) => find_values(raw, name, hit),
            },
            _ => self.map().get_all(name).iter().any(|v| hit(v.as_bytes())),
        }
    }
}

fn build(head: &Bytes) -> HeaderMap {
    parse_head(head).map(|(_, map, _)| map).unwrap_or_default()
}

#[inline]
fn find_packed_value<'a>(mut data: &'a [u8], name: &str, wanted: &[u8]) -> Option<&'a [u8]> {
    let lower = !crate::util::has_ascii_uppercase(name);
    let wlen = wanted.len();
    while let Some((k, v)) = next_packed(&mut data) {
        if k.len() == wlen
            && if lower {
                k == wanted
            } else {
                k.eq_ignore_ascii_case(wanted)
            }
        {
            return Some(v);
        }
    }
    None
}

#[inline]
pub(crate) fn text(value: &[u8]) -> Option<&str> {
    if is_valid_ascii_header_bytes(value) {
        // SAFETY: every byte is in `0x20..=0x7e` or `0x09`, which is valid ASCII and therefore valid UTF-8.
        Some(unsafe { std::str::from_utf8_unchecked(value) })
    } else {
        None
    }
}

#[inline]
pub(super) fn swar_all_vchar_or_space(chunk: &[u8; 8]) -> bool {
    let w = u64::from_ne_bytes(*chunk);
    const HI: u64 = 0x8080_8080_8080_8080;
    ((w | w.wrapping_sub(0x2020_2020_2020_2020) | w.wrapping_add(0x0101_0101_0101_0101)) & HI) == 0
}

#[inline]
fn is_valid_ascii_header_bytes(value: &[u8]) -> bool {
    let (chunks, remainder) = value.as_chunks::<8>();
    for chunk in chunks {
        if !swar_all_vchar_or_space(chunk)
            && !chunk.iter().all(|&b| b.wrapping_sub(32) < 95 || b == b'\t')
        {
            return false;
        }
    }
    remainder
        .iter()
        .all(|&b| b.wrapping_sub(32) < 95 || b == b'\t')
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

#[cfg(kani)]
#[path = "fields_proofs.rs"]
mod proofs;
