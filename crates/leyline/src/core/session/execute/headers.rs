use std::borrow::Cow;

use http::Method;
use http::header::{AUTHORIZATION, USER_AGENT};
use url::Url;

use super::super::header_merge::apply_extra_headers;
use super::journey::Journey;
use super::{RequestContext, SiteContext, fetch_site_for, referer_for};
use crate::core::FetchSite;
use crate::core::config::Origin;
use crate::core::headers::{HeaderList, reorder};
use crate::core::request_headers::{self, HeaderKey};
use crate::core::session::Session;
use crate::header_str::HeaderStr;
use crate::profile::RequestKind;
use crate::profile::preset::{HeaderContext, Plan};
use crate::util::{cross_origin_header, header_first, header_position};
use crate::wire::HeaderPair;
use crate::wire::RequestHeaders;
use crate::wire::{Body, BodyKind, Scheme};

impl Session {
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct per-attempt input with no shared owner"
    )]
    pub(super) fn attempt_headers(
        &self,
        plan: &Plan,
        request: RequestContext<'_>,
        current_url: &Url,
        current_method: &Method,
        current_body: &Body,
        extra_headers: Option<&HeaderList>,
        strip_sensitive: bool,
        header_order: Option<&[String]>,
    ) -> Vec<HeaderPair> {
        let referer = request.referer;
        let ctx = self.header_context(&request);
        let mut headers = plan.headers(&ctx, !matches!(current_body.0, BodyKind::Empty));
        let extra_cap = extra_headers.map_or(0, HeaderList::len)
            + usize::from(!matches!(current_body.0, BodyKind::Empty));
        if extra_cap > 0 {
            headers.reserve(extra_cap);
        }
        if plan.has_origin() {
            shape_origin(&mut headers, current_method, request.origin_downgrade);
        }
        let caller_has = |name: &str| extra_headers.is_some_and(|h| h.get(name).is_some());
        if caller_has(USER_AGENT.as_str()) {
            headers.retain(|(name, _)| !client_hint(name) || caller_has(name));
        }
        self.merge_session_headers(&mut headers, extra_headers, strip_sensitive, current_url);

        if let Some(extra) = extra_headers {
            apply_extra_headers(&mut headers, extra, strip_sensitive);
        }
        if request.initiated {
            add_referer(&mut headers, referer);
        }

        set_content_length(&mut headers, current_method, current_body);

        self.add_jar_cookie(&mut headers, current_url, &request.site, current_method);

        if let Some(order) = header_order
            .map(Cow::Borrowed)
            .or_else(|| self.session_header_order())
        {
            reorder(&mut headers, &order);
        }

        headers
    }

    fn header_context<'a>(&'a self, request: &RequestContext<'a>) -> HeaderContext<'a> {
        let referer = request.referer;
        HeaderContext {
            origin: request.origin,
            referer,
            fetch_site: request.site.fetch_site.as_str(),
            navigation_site: if request.initiated {
                request.site.fetch_site.as_str()
            } else {
                FetchSite::None.as_str()
            },
            navigation_referer: if request.initiated { referer } else { "" },
            ..HeaderContext::session(
                &self.inner.user_agent,
                &self.inner.sec_ch_ua,
                &self.inner.accept_language,
                self.inner.platform,
            )
        }
    }

    pub(super) fn leg_headers(
        &self,
        journey: &Journey,
        preset: Option<RequestKind>,
        header_order: Option<&[String]>,
    ) -> RequestHeaders {
        let has_cookies = self.stores_cookies() && !self.inner.inputs.jar().is_empty();
        let extra = journey.authorized.as_ref().or(journey.extra.as_ref());
        let plain = extra.is_none() && header_order.is_none();
        let strip_sensitive = journey.strips_credentials();
        if plain
            && preset.is_none()
            && !self.impersonates()
            && !strip_sensitive
            && self.caches_headers(journey, has_cookies)
            && matches!(journey.method, Method::GET | Method::HEAD)
        {
            return self.bare_headers_for(&journey.url, &journey.method, &journey.body);
        }
        let plan = self.inner.header_plan.plan(preset);
        let origin = journey.origin_of(&journey.url);
        let referrer = (journey.initiated || plan.reads_referer()).then(|| journey.referrer());
        let referer = referrer.as_deref().map_or(Cow::Borrowed(""), |referrer| {
            referer_for(Some(referrer), &journey.url, &origin)
        });
        let fetch_site = if plan.reads_site() || has_cookies {
            fetch_site_for(journey.initiator.as_deref(), &journey.chain, &journey.url)
        } else {
            FetchSite::CrossSite
        };
        let initiator = journey
            .initiator
            .as_deref()
            .filter(|url| Scheme::of(url).is_some());
        let initiator_origin = initiator.map(|url| journey.origin_of(url));
        let downgrade = initiator.is_some_and(|url| Origin::downgrades(url, &journey.url));
        let original_origin = journey.original_origin();
        let request_origin = match (&initiator_origin, journey.tainted) {
            (_, true) => "null",
            (Some(origin), false) => origin.as_ref(),
            (None, false) => original_origin.as_ref(),
        };
        let build = || {
            self.attempt_headers(
                plan,
                RequestContext {
                    origin: request_origin,
                    origin_downgrade: downgrade,
                    referer: &referer,
                    initiated: journey.initiated,
                    site: SiteContext {
                        fetch_site,
                        initiator: journey.initiator.as_deref(),
                        chain: &journey.chain,
                    },
                },
                &journey.url,
                &journey.method,
                &journey.body,
                extra,
                strip_sensitive,
                header_order,
            )
        };
        if !plain || strip_sensitive || !self.caches_headers(journey, has_cookies) {
            return build().into();
        }
        let key = HeaderKey {
            session: self.inner.header_id.get(),
            preset,
            method: journey.method.as_str(),
            origin: request_origin,
            referer: &referer,
            site: fetch_site,
            downgrade,
        };
        request_headers::cached(&key, build)
    }

    pub(super) fn can_append_extra(&self, base: &RequestHeaders, extra: &HeaderList) -> bool {
        if extra.is_empty() {
            return true;
        }
        if self.impersonates() && extra.contains_lower("user-agent") {
            return false;
        }
        if base.is_h2_ready() {
            !base.iter().any(|(k, _)| extra.contains_lower(k))
        } else {
            !base.iter().any(|(k, _)| extra.get(k).is_some())
        }
    }

    pub(super) fn fast_headers_with_extra(
        &self,
        url: &Url,
        method: &Method,
        body: &Body,
        preset: Option<RequestKind>,
        extra: &HeaderList,
    ) -> Option<RequestHeaders> {
        let mut headers = self.fast_headers_for(url, method, body, preset);
        if extra.is_empty() {
            return Some(headers);
        }
        if self.impersonates() && extra.get("user-agent").is_some() {
            return None;
        }
        let pairs = headers.to_mut();
        pairs.retain(|(k, _)| extra.get(k).is_none());
        pairs.reserve(extra.len());
        for (k, v) in extra.iter() {
            let value = v.to_str().ok()?;
            pairs.push((
                Cow::Owned(k.as_str().to_owned()),
                HeaderStr::from(value.to_owned()),
            ));
        }
        Some(headers)
    }

    #[inline]
    pub(super) fn fast_headers_for_target(
        &self,
        target: &crate::core::into_url::TargetUrl,
        method: &Method,
        body: &Body,
        preset: Option<RequestKind>,
    ) -> RequestHeaders {
        if let Some(origin) = target.fast_origin() {
            if let Some(hit) = self
                .inner
                .bare_headers
                .get_fast_origin(origin, preset, method)
            {
                return hit;
            }
            let headers = self.fast_headers_for(target.origin_url(), method, body, preset);
            self.inner
                .bare_headers
                .store_fast_origin(origin, preset, method, &headers);
            return headers;
        }
        self.fast_headers_for(target.origin_url(), method, body, preset)
    }

    pub(super) fn fast_headers_for(
        &self,
        url: &Url,
        method: &Method,
        body: &Body,
        preset: Option<RequestKind>,
    ) -> RequestHeaders {
        if !self.impersonates() && preset.is_none() {
            return self.bare_headers_for(url, method, body);
        }
        let plan = self.inner.header_plan.plan(preset);
        let origin = Origin::ascii(url);
        let referrer = plan.reads_referer().then(|| match &origin {
            Cow::Borrowed(orig) if url.path().starts_with('/') => {
                Cow::Borrowed(&url.as_str()[..=orig.len()])
            }
            orig => Cow::Owned(format!("{orig}/")),
        });
        let referer = referrer
            .as_deref()
            .map_or(Cow::Borrowed(""), |r| referer_for(Some(r), url, &origin));
        let fetch_site = if plan.reads_site() {
            FetchSite::of(url, url)
        } else {
            FetchSite::CrossSite
        };
        let key = HeaderKey {
            session: self.inner.header_id.get(),
            preset,
            method: method.as_str(),
            origin: &origin,
            referer: &referer,
            site: fetch_site,
            downgrade: false,
        };
        self.inner.bare_headers.get_or_init_keyed(&key, || {
            self.attempt_headers(
                plan,
                RequestContext {
                    origin: &origin,
                    origin_downgrade: false,
                    referer: &referer,
                    initiated: false,
                    site: SiteContext {
                        fetch_site,
                        initiator: Some(url),
                        chain: &[],
                    },
                },
                url,
                method,
                body,
                None,
                false,
                None,
            )
        })
    }

    pub(super) fn bare_headers_for(
        &self,
        url: &Url,
        method: &Method,
        body: &Body,
    ) -> RequestHeaders {
        self.inner.bare_headers.get_or_init(|| {
            let plan = self.inner.header_plan.plan(None);
            self.attempt_headers(
                plan,
                RequestContext {
                    origin: "",
                    origin_downgrade: false,
                    referer: "",
                    initiated: false,
                    site: SiteContext {
                        fetch_site: FetchSite::CrossSite,
                        initiator: None,
                        chain: &[],
                    },
                },
                url,
                method,
                body,
                None,
                false,
                None,
            )
        })
    }

    fn caches_headers(&self, journey: &Journey, has_cookies: bool) -> bool {
        !journey.initiated
            && matches!(journey.body.0, BodyKind::Empty)
            && self.inner.inputs.credential.is_none()
            && !has_cookies
    }

    pub(super) fn audit_copy(&self, headers: &[HeaderPair]) -> Vec<(String, String)> {
        #[cfg(feature = "scrape")]
        {
            if self.inner.audit_tls.is_none() {
                return Vec::new();
            }
            headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        }
        #[cfg(not(feature = "scrape"))]
        {
            let _ = headers;
            Vec::new()
        }
    }

    pub(in crate::core::session) fn merge_session_headers(
        &self,
        headers: &mut Vec<HeaderPair>,
        caller: Option<&HeaderList>,
        strip_sensitive: bool,
        target: &Url,
    ) {
        if self.inner.header_plan.append().is_empty()
            && self.inner.default_headers.is_empty()
            && self.inner.inputs.credential.is_none()
        {
            return;
        }
        let caller_has = |name: &str| caller.is_some_and(|h| h.get(name).is_some());
        let profile = self
            .inner
            .header_plan
            .append()
            .iter()
            .map(|(k, v)| (k.as_str(), HeaderStr::from_static(v.as_str()), false));
        let session = self.session_defaults(target).map(|(k, v)| (k, v, true));
        let mut set = vec![false; headers.len()];
        for (k, v, repeats) in profile.chain(session) {
            if caller_has(k) || (strip_sensitive && cross_origin_header(k)) {
                continue;
            }
            let same = |(hk, _): &HeaderPair| hk.eq_ignore_ascii_case(k);
            let at = match header_position(headers, k) {
                Some(first) if !set[first] => {
                    headers[first].1 = v;
                    set[first] = repeats;
                    continue;
                }
                Some(first) => first + headers[first..].iter().take_while(|&h| same(h)).count(),
                None => headers.len(),
            };
            headers.insert(at, (Cow::Owned(k.to_owned()), v));
            set.insert(at, repeats);
        }
    }

    fn session_defaults<'a>(&'a self, target: &Url) -> impl Iterator<Item = (&'a str, HeaderStr)> {
        let credential = self
            .inner
            .inputs
            .credential
            .as_ref()
            .filter(|_| self.credential_in_scope(target));
        let defaults = &self.inner.default_headers;
        let slot = credential.map_or(defaults.len(), |c| c.slot.min(defaults.len()));
        let pair = |(k, v): &'a (String, HeaderStr)| (k.as_str(), v.clone());
        defaults[..slot]
            .iter()
            .map(pair)
            .chain(credential.map(|c| (AUTHORIZATION.as_str(), c.value())))
            .chain(defaults[slot..].iter().map(pair))
    }

    pub(in crate::core::session) fn credential_in_scope(&self, target: &Url) -> bool {
        self.inner
            .inputs
            .base_url
            .as_ref()
            .is_none_or(|base| Origin::same(base, target))
    }

    pub(in crate::core::session) fn add_jar_cookie(
        &self,
        headers: &mut Vec<HeaderPair>,
        url: &Url,
        site: &SiteContext<'_>,
        method: &Method,
    ) {
        if !self.stores_cookies()
            || self.inner.inputs.jar().is_empty()
            || headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        {
            return;
        }
        let chain_rule = self.samesite_checks_redirect_chain();
        let computed = || {
            if chain_rule {
                site.fetch_site == FetchSite::CrossSite
            } else {
                site.initiator
                    .is_none_or(|initiator| FetchSite::of(initiator, url) == FetchSite::CrossSite)
            }
        };
        let cross_site = match header_first(headers, "sec-fetch-site").map(FetchSite::parse) {
            Some(sent) if sent == Some(site.fetch_site) => computed(),
            Some(Some(FetchSite::None)) => {
                chain_rule
                    && site.chain.first().is_some_and(|first| {
                        FetchSite::across(first, site.chain.iter().chain([url]))
                            == FetchSite::CrossSite
                    })
            }
            Some(sent) => sent == Some(FetchSite::CrossSite),
            None => computed(),
        };
        let safe_method = crate::wire::is_retrieval(method);
        let top_level = header_first(headers, "sec-fetch-dest")
            .is_none_or(|dest| dest.eq_ignore_ascii_case("document"));
        if let Some(cookie_val) =
            self.inner
                .inputs
                .jar()
                .cookie_header_for(url, cross_site, safe_method && top_level)
        {
            headers.push(("cookie".into(), HeaderStr::from(cookie_val)));
        }
    }

    fn samesite_checks_redirect_chain(&self) -> bool {
        self.inner
            .identity
            .as_ref()
            .and_then(crate::core::Identity::http)
            .or(self.inner.browser)
            .is_some_and(|browser| browser.family().samesite_checks_redirect_chain())
    }

    pub(in crate::core::session) fn session_header_order(&self) -> Option<Cow<'_, [String]>> {
        self.inner
            .header_order
            .as_deref()
            .or_else(|| self.inner.header_plan.order())
            .map(Cow::Borrowed)
    }
}

const CORS_MODES: [&str; 2] = ["cors", "websocket"];

fn add_referer(headers: &mut Vec<HeaderPair>, referer: &str) {
    if !referer.is_empty() && header_first(headers, "referer").is_none() {
        headers.push(("referer".into(), HeaderStr::from(referer)));
    }
}

fn set_content_length(headers: &mut Vec<HeaderPair>, method: &Method, body: &Body) {
    if matches!(body.0, BodyKind::Empty) {
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-length"));
        if matches!(*method, Method::POST | Method::PUT | Method::PATCH) {
            headers.insert(0, ("content-length".into(), HeaderStr::from_static("0")));
        }
    } else if let Some(len) = body.len_hint() {
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-length"));
        headers.insert(0, ("content-length".into(), HeaderStr::from_u64(len)));
    }
}

fn shape_origin(headers: &mut Vec<HeaderPair>, method: &Method, downgrade: bool) {
    if !sends_origin(method, headers) {
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("origin"));
    } else if downgrade && !cors_mode(headers) {
        for (k, v) in headers.iter_mut() {
            if k.eq_ignore_ascii_case("origin") {
                *v = HeaderStr::from_static("null");
            }
        }
    }
}

fn cors_mode(headers: &[HeaderPair]) -> bool {
    header_first(headers, "sec-fetch-mode")
        .is_some_and(|mode| CORS_MODES.iter().any(|m| mode.eq_ignore_ascii_case(m)))
}

fn sends_origin(method: &Method, headers: &[HeaderPair]) -> bool {
    if !crate::wire::is_retrieval(method) {
        return true;
    }
    let cors = cors_mode(headers);
    let cross_origin = header_first(headers, "sec-fetch-site")
        .is_some_and(|site| FetchSite::parse(site) != Some(FetchSite::SameOrigin));
    cors && cross_origin
}

const CLIENT_HINT: &str = "sec-ch-ua";

fn client_hint(name: &str) -> bool {
    crate::util::starts_with_ignore_ascii_case(name, CLIENT_HINT)
}
