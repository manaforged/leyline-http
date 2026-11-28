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

thread_local! {
    static LAST: RefCell<[Option<Arc<Url>>; URL_CACHE_SLOTS]> =
        const { RefCell::new([const { None }; URL_CACHE_SLOTS]) };
}

fn parse_with_base(raw: &str, base: Option<&Url>) -> Result<Url> {
    shared_with_base(raw, base).map(Arc::unwrap_or_clone)
}

fn shared_with_base(raw: &str, base: Option<&Url>) -> Result<Arc<Url>> {
    if let Some(url) = LAST.with_borrow(|slots| {
        slots[0]
            .as_ref()
            .filter(|u| u.as_str() == raw)
            .map(Arc::clone)
    }) {
        return Ok(url);
    }
    if let Some(url) = LAST.with_borrow_mut(|slots| {
        let pos = slots
            .iter()
            .skip(1)
            .position(|slot| slot.as_ref().is_some_and(|u| u.as_str() == raw))?
            + 1;
        slots[..=pos].rotate_right(1);
        slots[0].clone()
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
                slots[0] = Some(Arc::clone(&shared));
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
