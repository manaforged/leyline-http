use std::sync::Arc;

use crate::core::attempt::Attempt;
use crate::error::{Error, Kind, Result};

const DEFAULT_REDIRECTS: usize = 10;
#[cfg(feature = "scrape")]
const DEFAULT_ROBOTS_REDIRECTS: usize = 5;
const CUSTOM_MAX_REDIRECTS: usize = 32;

#[doc = include_str!("../../../docs/redirect.md")]
#[derive(Clone)]
#[non_exhaustive]
#[must_use]
pub struct Redirect {
    kind: RedirectKind,
    #[cfg_attr(
        not(feature = "scrape"),
        expect(dead_code, reason = "read by for_robots under scrape")
    )]
    configured: bool,
}

type RedirectFn = Arc<dyn Fn(&Attempt<'_>) -> bool + Send + Sync>;

impl std::panic::UnwindSafe for Redirect {}
impl std::panic::RefUnwindSafe for Redirect {}

#[derive(Clone)]
enum RedirectKind {
    Limited(usize),
    None,
    Custom(RedirectFn),
}

impl std::fmt::Debug for Redirect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.kind {
            RedirectKind::Limited(n) => f.debug_tuple("Redirect::Limited").field(n).finish(),
            RedirectKind::None => f.write_str("Redirect::None"),
            RedirectKind::Custom(_) => f.write_str("Redirect::Custom(..)"),
        }
    }
}

impl From<usize> for Redirect {
    fn from(max: usize) -> Self {
        Self::limit(max)
    }
}

impl Default for Redirect {
    fn default() -> Self {
        Self::limit(DEFAULT_REDIRECTS)
    }
}

impl Redirect {
    pub(crate) fn unset() -> Self {
        Self {
            kind: RedirectKind::Limited(DEFAULT_REDIRECTS),
            configured: false,
        }
    }

    #[cfg(feature = "scrape")]
    pub(crate) fn for_robots(&self) -> Self {
        if self.configured {
            self.clone()
        } else {
            Self::limit(DEFAULT_ROBOTS_REDIRECTS)
        }
    }

    /// Follows at most `max` redirects; the default is 10.
    pub fn limit(max: usize) -> Self {
        Self {
            kind: RedirectKind::Limited(max),
            configured: true,
        }
    }

    /// Follows no redirects.
    pub fn none() -> Self {
        Self {
            kind: RedirectKind::None,
            configured: true,
        }
    }

    /// Follows a redirect when the closure returns true for its `Attempt`.
    pub fn custom<F>(f: F) -> Self
    where
        F: Fn(&Attempt<'_>) -> bool + Send + Sync + 'static,
    {
        Self {
            kind: RedirectKind::Custom(Arc::new(f)),
            configured: true,
        }
    }

    #[cfg(feature = "html")]
    pub(crate) fn hop_limit(&self) -> Option<usize> {
        match self.kind {
            RedirectKind::Limited(n) => Some(n),
            RedirectKind::None => Some(0),
            RedirectKind::Custom(_) => None,
        }
    }

    pub(crate) fn approved_hop(
        &self,
        status: u16,
        url: &url::Url,
        location: &str,
        previous: &[url::Url],
    ) -> Option<url::Url> {
        let hop = crate::util::without_userinfo(url.clone());
        self.follows(&Attempt::redirect(status, &hop, Some(location), previous))
            .then_some(hop)
    }

    pub(crate) fn check_hops(&self, hops: usize) -> Result<()> {
        let max = match self.kind {
            RedirectKind::Limited(n) => n,
            RedirectKind::None => 0,
            RedirectKind::Custom(_) => CUSTOM_MAX_REDIRECTS,
        };
        if hops > max {
            return Err(
                Error::new(Kind::Redirect).with_message(format!("too many redirects (max {max})"))
            );
        }
        Ok(())
    }

    pub(crate) fn follows(&self, attempt: &Attempt<'_>) -> bool {
        match &self.kind {
            RedirectKind::Limited(max) => attempt.previous().len() < *max,
            RedirectKind::None => false,
            RedirectKind::Custom(f) => f(attempt),
        }
    }
}
