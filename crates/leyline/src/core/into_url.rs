use std::cell::RefCell;
use std::sync::Arc;

use url::Url;

use crate::error::{Error, Kind, Result};
use crate::wire::Scheme;

pub(crate) struct FastOrigin {
    base: Arc<Url>,
    origin_len: usize,
    scheme: Scheme,
    host: Box<str>,
    port: u16,
    authority: Box<str>,
}

const INLINE_TAIL_CAP: usize = 48;

#[derive(Clone)]
pub(crate) enum InlineTail {
    Inline { buf: [u8; INLINE_TAIL_CAP], len: u8 },
    Heap(Box<str>),
}

impl InlineTail {
    #[inline]
    fn from_str(s: &str) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= INLINE_TAIL_CAP {
            let mut buf = [0u8; INLINE_TAIL_CAP];
            buf[..bytes.len()].copy_from_slice(bytes);
            Self::Inline {
                buf,
                len: bytes.len() as u8,
            }
        } else {
            Self::Heap(Box::<str>::from(s))
        }
    }

    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Inline { buf, len } => {
                std::str::from_utf8(&buf[..usize::from(*len)])
                    .expect("invariant: InlineTail stores valid UTF-8")
            }
            Self::Heap(s) => s,
        }
    }
}

#[derive(Clone)]
pub(crate) enum TargetUrl {
    Full(Arc<Url>),
    Fast {
        origin: Arc<FastOrigin>,
        tail: InlineTail,
    },
}

impl TargetUrl {
    #[inline]
    pub(crate) fn scheme(&self) -> Option<Scheme> {
        match self {
            Self::Full(u) => Scheme::of(u),
            Self::Fast { origin, .. } => Some(origin.scheme),
        }
    }

    #[inline]
    pub(crate) fn is_http_or_https(&self) -> bool {
        match self {
            Self::Full(u) => matches!(u.scheme(), "http" | "https"),
            Self::Fast { .. } => true,
        }
    }

    #[inline]
    pub(crate) fn host_port(&self) -> Result<(&str, u16)> {
        match self {
            Self::Full(u) => crate::wire::host_port(u),
            Self::Fast { origin, .. } => Ok((&origin.host, origin.port)),
        }
    }

    #[inline]
    pub(crate) fn host_str(&self) -> Option<&str> {
        match self {
            Self::Full(u) => u.host_str(),
            Self::Fast { origin, .. } => Some(&origin.host),
        }
    }

    #[inline]
    pub(crate) fn authority(&self) -> &str {
        match self {
            Self::Full(u) => &u[url::Position::BeforeHost..url::Position::AfterPort],
            Self::Fast { origin, .. } => &origin.authority,
        }
    }

    #[inline]
    pub(crate) fn request_target(&self) -> &str {
        match self {
            Self::Full(u) => crate::util::request_target(u),
            Self::Fast { tail, .. } => tail.as_str(),
        }
    }

    #[inline]
    pub(crate) fn origin_url(&self) -> &Url {
        match self {
            Self::Full(u) => u,
            Self::Fast { origin, .. } => &origin.base,
        }
    }

    #[inline]
    pub(crate) fn fast_origin(&self) -> Option<&Arc<FastOrigin>> {
        match self {
            Self::Full(_) => None,
            Self::Fast { origin, .. } => Some(origin),
        }
    }

    #[inline]
    pub(crate) fn as_full(&self) -> Option<&Arc<Url>> {
        match self {
            Self::Full(u) => Some(u),
            Self::Fast { .. } => None,
        }
    }

    pub(crate) fn to_url(&self) -> Arc<Url> {
        match self {
            Self::Full(u) => Arc::clone(u),
            Self::Fast { origin, tail } => materialize_url(&origin.base, tail.as_str()),
        }
    }

    pub(crate) fn into_url(self) -> Arc<Url> {
        match self {
            Self::Full(u) => u,
            Self::Fast { origin, tail } => materialize_url(&origin.base, tail.as_str()),
        }
    }
}

impl From<Arc<Url>> for TargetUrl {
    #[inline]
    fn from(url: Arc<Url>) -> Self {
        Self::Full(url)
    }
}

fn materialize_url(base: &Url, tail: &str) -> Arc<Url> {
    let mut u = base.clone();
    if u.fragment().is_some() {
        u.set_fragment(None);
    }
    match tail.split_once('?') {
        Some((path, query)) => {
            u.set_path(path);
            u.set_query(Some(query));
        }
        None => {
            u.set_path(tail);
            if u.query().is_some() {
                u.set_query(None);
            }
        }
    }
    Arc::new(u)
}

pub(crate) mod sealed {
    use std::sync::Arc;

    use url::Url;

    use super::TargetUrl;
    use crate::error::Result;

    pub trait Sealed {
        fn shared_url(self, base: Option<&Url>) -> Result<Arc<Url>>
        where
            Self: super::IntoUrl + Sized,
        {
            self.into_url_with_base(base).map(Arc::new)
        }

        #[expect(
            private_interfaces,
            reason = "sealed::Sealed is crate-private and not re-exported"
        )]
        fn target_url(self, base: Option<&Url>) -> Result<TargetUrl>
        where
            Self: super::IntoUrl + Sized,
        {
            self.shared_url(base).map(TargetUrl::Full)
        }
    }
}

/// Converts a value into a parsed `Url`.
pub trait IntoUrl: sealed::Sealed {
    /// Parses the value as a URL and fails when it is not a valid absolute URL.
    fn into_url(self) -> Result<Url>;

    #[doc(hidden)]
    fn into_url_with_base(self, base: Option<&Url>) -> Result<Url>
    where
        Self: Sized,
    {
        let _ = base;
        self.into_url()
    }
}

const URL_CACHE_SLOTS: usize = 8;

struct CachedUrl {
    url: Arc<Url>,
    origin: Option<Arc<FastOrigin>>,
}

impl CachedUrl {
    fn new(url: Arc<Url>) -> Self {
        let origin = build_fast_origin(&url).map(Arc::new);
        Self { url, origin }
    }
}

fn build_fast_origin(url: &Arc<Url>) -> Option<FastOrigin> {
    let scheme = Scheme::of(url)?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let s = url.as_str();
    let after_scheme = url.scheme().len() + 3;
    let origin_len = s.get(after_scheme..)?.find('/').map(|off| after_scheme + off)?;
    let (host, port) = crate::wire::host_port(url).ok()?;
    let authority = &url[url::Position::BeforeHost..url::Position::AfterPort];
    Some(FastOrigin {
        base: Arc::clone(url),
        origin_len,
        scheme,
        host: Box::<str>::from(host),
        port,
        authority: Box::<str>::from(authority),
    })
}

const CLEAN_TAIL: [bool; 256] = {
    let mut table = [false; 256];
    let mut b = b'!' as usize;
    while b <= b'~' as usize {
        table[b] = !matches!(
            b as u8,
            b'#' | b'\\' | b'%' | b'"' | b'<' | b'>' | b'\'' | b'`' | b'{' | b'}' | b'^' | b'|'
        );
        b += 1;
    }
    table
};

#[inline]
fn is_clean_path_and_query(tail: &str) -> bool {
    let bytes = tail.as_bytes();
    if bytes.first() != Some(&b'/') {
        return false;
    }
    let mut prev_slash = false;
    for &b in bytes {
        if !CLEAN_TAIL[b as usize] || (prev_slash && b == b'.') {
            return false;
        }
        prev_slash = b == b'/';
    }
    true
}

#[inline]
fn try_fast_from_cached(cached: &CachedUrl, raw: &str) -> Option<TargetUrl> {
    let origin = cached.origin.as_ref()?;
    let origin_len = origin.origin_len;
    if raw.len() <= origin_len {
        return None;
    }
    if raw.as_bytes().get(..origin_len) != origin.base.as_str().as_bytes().get(..origin_len) {
        return None;
    }
    let tail = &raw[origin_len..];
    if !is_clean_path_and_query(tail) {
        return None;
    }
    Some(TargetUrl::Fast {
        origin: Arc::clone(origin),
        tail: InlineTail::from_str(tail),
    })
}

thread_local! {
    static LAST: RefCell<[Option<CachedUrl>; URL_CACHE_SLOTS]> =
        const { RefCell::new([const { None }; URL_CACHE_SLOTS]) };
}

fn parse_with_base(raw: &str, base: Option<&Url>) -> Result<Url> {
    shared_with_base(raw, base).map(Arc::unwrap_or_clone)
}

fn shared_with_base(raw: &str, base: Option<&Url>) -> Result<Arc<Url>> {
    target_with_base(raw, base).map(TargetUrl::into_url)
}

fn target_with_base(raw: &str, base: Option<&Url>) -> Result<TargetUrl> {
    if let Some(target) = LAST.with_borrow(|slots| {
        let first = slots[0].as_ref()?;
        if first.url.as_str() == raw {
            return Some(TargetUrl::Full(Arc::clone(&first.url)));
        }
        try_fast_from_cached(first, raw)
    }) {
        return Ok(target);
    }
    if let Some(target) = LAST.with_borrow_mut(|slots| {
        if let Some(pos) = slots
            .iter()
            .skip(1)
            .position(|slot| slot.as_ref().is_some_and(|u| u.url.as_str() == raw))
        {
            let idx = pos + 1;
            slots[..=idx].rotate_right(1);
            return slots[0]
                .as_ref()
                .map(|c| TargetUrl::Full(Arc::clone(&c.url)));
        }
        for idx in 1..URL_CACHE_SLOTS {
            if let Some(cached) = slots[idx].as_ref()
                && let Some(target) = try_fast_from_cached(cached, raw)
            {
                slots[..=idx].rotate_right(1);
                return Some(target);
            }
        }
        None
    }) {
        return Ok(target);
    }
    if raw.as_bytes().iter().any(u8::is_ascii_control) {
        return Err(Error::new(Kind::Url).with_message("URL contains a control character"));
    }
    match (Url::parse(raw), base) {
        (Ok(url), _) if url.as_str() == raw => {
            let shared = Arc::new(url);
            LAST.with_borrow_mut(|slots| {
                slots.rotate_right(1);
                slots[0] = Some(CachedUrl::new(Arc::clone(&shared)));
            });
            Ok(TargetUrl::Full(shared))
        }
        (Err(url::ParseError::RelativeUrlWithoutBase), Some(base)) => base
            .join(raw)
            .map(|u| TargetUrl::Full(Arc::new(u)))
            .map_err(Error::from),
        (parsed, _) => parsed
            .map(|u| TargetUrl::Full(Arc::new(u)))
            .map_err(Error::from),
    }
}

impl sealed::Sealed for &str {
    fn shared_url(self, base: Option<&Url>) -> Result<Arc<Url>> {
        shared_with_base(self, base)
    }

    #[expect(
        private_interfaces,
        reason = "sealed::Sealed is crate-private and not re-exported"
    )]
    fn target_url(self, base: Option<&Url>) -> Result<TargetUrl> {
        target_with_base(self, base)
    }
}
impl IntoUrl for &str {
    fn into_url(self) -> Result<Url> {
        parse_with_base(self, None)
    }

    fn into_url_with_base(self, base: Option<&Url>) -> Result<Url> {
        parse_with_base(self, base)
    }
}

impl sealed::Sealed for String {
    fn shared_url(self, base: Option<&Url>) -> Result<Arc<Url>> {
        shared_with_base(&self, base)
    }

    #[expect(
        private_interfaces,
        reason = "sealed::Sealed is crate-private and not re-exported"
    )]
    fn target_url(self, base: Option<&Url>) -> Result<TargetUrl> {
        target_with_base(&self, base)
    }
}
impl IntoUrl for String {
    fn into_url(self) -> Result<Url> {
        self.as_str().into_url()
    }

    fn into_url_with_base(self, base: Option<&Url>) -> Result<Url> {
        parse_with_base(&self, base)
    }
}

impl sealed::Sealed for &String {
    fn shared_url(self, base: Option<&Url>) -> Result<Arc<Url>> {
        shared_with_base(self, base)
    }

    #[expect(
        private_interfaces,
        reason = "sealed::Sealed is crate-private and not re-exported"
    )]
    fn target_url(self, base: Option<&Url>) -> Result<TargetUrl> {
        target_with_base(self, base)
    }
}
impl IntoUrl for &String {
    fn into_url(self) -> Result<Url> {
        self.as_str().into_url()
    }

    fn into_url_with_base(self, base: Option<&Url>) -> Result<Url> {
        parse_with_base(self, base)
    }
}

impl sealed::Sealed for Url {}
impl IntoUrl for Url {
    fn into_url(self) -> Result<Url> {
        Ok(self)
    }
}

impl sealed::Sealed for &Url {}
impl IntoUrl for &Url {
    fn into_url(self) -> Result<Url> {
        Ok(self.clone())
    }
}
