use std::cell::RefCell;
use std::sync::Arc;

use url::Url;

use crate::error::{Error, Kind, Result};

pub(crate) mod sealed {
    use std::sync::Arc;

    use url::Url;

    use crate::error::Result;

    pub trait Sealed {
        fn shared_url(self, base: Option<&Url>) -> Result<Arc<Url>>
        where
            Self: super::IntoUrl + Sized,
        {
            self.into_url_with_base(base).map(Arc::new)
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
    origin_len: usize,
}

impl CachedUrl {
    fn new(url: Arc<Url>) -> Self {
        let origin_len = origin_prefix_len(&url);
        Self { url, origin_len }
    }
}

fn origin_prefix_len(url: &Url) -> usize {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return 0;
    }
    let s = url.as_str();
    let after_scheme = url.scheme().len() + 3;
    s.get(after_scheme..)
        .and_then(|rest| rest.find('/'))
        .map_or(0, |off| after_scheme + off)
}

#[inline]
fn is_clean_path_and_query(tail: &str) -> bool {
    let bytes = tail.as_bytes();
    if bytes.first() != Some(&b'/') {
        return false;
    }
    let mut prev_slash = false;
    for &b in bytes {
        if !(b'!'..=b'~').contains(&b)
            || matches!(
                b,
                b'#' | b'\\' | b'%' | b'"' | b'<' | b'>' | b'\'' | b'`' | b'{' | b'}' | b'^' | b'|'
            )
        {
            return false;
        }
        if prev_slash && b == b'.' {
            return false;
        }
        prev_slash = b == b'/';
    }
    true
}

fn try_from_cached_origin(cached: &CachedUrl, raw: &str) -> Option<Arc<Url>> {
    let origin_len = cached.origin_len;
    if origin_len == 0 || raw.len() <= origin_len {
        return None;
    }
    if raw.as_bytes().get(..origin_len) != cached.url.as_str().as_bytes().get(..origin_len) {
        return None;
    }
    let tail = &raw[origin_len..];
    if !is_clean_path_and_query(tail) {
        return None;
    }
    let mut u = (*cached.url).clone();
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
    Some(Arc::new(u))
}

thread_local! {
    static LAST: RefCell<[Option<CachedUrl>; URL_CACHE_SLOTS]> =
        const { RefCell::new([const { None }; URL_CACHE_SLOTS]) };
}

fn parse_with_base(raw: &str, base: Option<&Url>) -> Result<Url> {
    shared_with_base(raw, base).map(Arc::unwrap_or_clone)
}

fn shared_with_base(raw: &str, base: Option<&Url>) -> Result<Arc<Url>> {
    let mut grow_slot0: Option<Arc<Url>> = None;
    if let Some(url) = LAST.with_borrow(|slots| {
        let first = slots[0].as_ref()?;
        if first.url.as_str() == raw {
            return Some(Arc::clone(&first.url));
        }
        let built = try_from_cached_origin(first, raw)?;
        if raw.len() > first.url.as_str().len() && raw.len() <= 256 {
            grow_slot0 = Some(Arc::clone(&built));
        }
        Some(built)
    }) {
        if let Some(longer) = grow_slot0 {
            LAST.with_borrow_mut(|slots| {
                slots[0] = Some(CachedUrl::new(longer));
            });
        }
        return Ok(url);
    }
    if let Some(url) = LAST.with_borrow_mut(|slots| {
        if let Some(pos) = slots
            .iter()
            .skip(1)
            .position(|slot| slot.as_ref().is_some_and(|u| u.url.as_str() == raw))
        {
            let idx = pos + 1;
            slots[..=idx].rotate_right(1);
            return slots[0].as_ref().map(|c| Arc::clone(&c.url));
        }
        for idx in 1..URL_CACHE_SLOTS {
            if let Some(cached) = slots[idx].as_ref()
                && let Some(url) = try_from_cached_origin(cached, raw)
            {
                slots[..=idx].rotate_right(1);
                return Some(url);
            }
        }
        None
    }) {
        return Ok(url);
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
            Ok(shared)
        }
        (Err(url::ParseError::RelativeUrlWithoutBase), Some(base)) => {
            base.join(raw).map(Arc::new).map_err(Error::from)
        }
        (parsed, _) => parsed.map(Arc::new).map_err(Error::from),
    }
}

impl sealed::Sealed for &str {
    fn shared_url(self, base: Option<&Url>) -> Result<Arc<Url>> {
        shared_with_base(self, base)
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
