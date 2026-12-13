/// Names where an extra header goes, relative to an anchor header in the profile's header order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HeaderPosition {
    /// Inserts the header before `sec-ch-ua`.
    BeforeSecChUa,
    /// Inserts the header after `sec-ch-ua`.
    AfterSecChUa,
    /// Inserts the header after `sec-ch-ua-mobile`.
    AfterSecChUaMobile,
    /// Inserts the header after `sec-ch-ua-platform`.
    AfterSecChUaPlatform,
    /// Inserts the header after `user-agent`.
    AfterUserAgent,
    /// Inserts the header after `accept`.
    AfterAccept,
    /// Inserts the header after `content-type`.
    AfterContentType,
    /// Inserts the header after `sec-fetch-dest`.
    AfterSecFetchDest,
    /// Inserts the header before `accept-encoding`.
    BeforeAcceptEncoding,
}

impl HeaderPosition {
    pub(crate) fn anchor_name(&self) -> &'static str {
        match self {
            Self::BeforeSecChUa | Self::AfterSecChUa => "sec-ch-ua",
            Self::AfterSecChUaMobile => "sec-ch-ua-mobile",
            Self::AfterSecChUaPlatform => "sec-ch-ua-platform",
            Self::AfterUserAgent => "user-agent",
            Self::AfterAccept => "accept",
            Self::AfterContentType => "content-type",
            Self::AfterSecFetchDest => "sec-fetch-dest",
            Self::BeforeAcceptEncoding => "accept-encoding",
        }
    }

    pub(crate) fn is_before(&self) -> bool {
        matches!(self, Self::BeforeSecChUa | Self::BeforeAcceptEncoding)
    }
}

pub(crate) fn infer_anchor(name: &str) -> Option<HeaderPosition> {
    if name.eq_ignore_ascii_case("origin") {
        Some(HeaderPosition::AfterContentType)
    } else if name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("x-requested-with")
        || name.eq_ignore_ascii_case("x-csrf-token")
        || name.eq_ignore_ascii_case("x-requested-by")
        || name.eq_ignore_ascii_case("x-api-key")
    {
        Some(HeaderPosition::AfterUserAgent)
    } else {
        None
    }
}
