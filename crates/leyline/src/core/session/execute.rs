use std::borrow::Cow;

use url::Url;

use crate::core::FetchSite;
use crate::pool::Prepared;

use self::auth::{DigestLeg, unreplayable_body};
use self::journey::Journey;
use super::Session;
use crate::core::Redirect;
use crate::core::config::Origin;
use crate::core::request::DraftBox;
use crate::core::response::{Response, ResponseBody};
use crate::error::{Error, Result};
use crate::util::{is_redirect_status, redirect_target, without_userinfo};
use crate::wire::Body;

mod auth;
mod fast_h1;
mod fast_h2;
mod headers;
mod journey;
mod response;

pub(super) use fast_h1::{FastH1, FastH1HeadCache};
pub(super) use fast_h2::{FastH2, FastH2HeadCache, FastPoll};

pub(super) trait SendMode: Send + 'static {
    fn send<'a>(
        session: &'a Session,
        req: Prepared<'a>,
        protocol: super::Protocol,
    ) -> impl std::future::Future<Output = Result<crate::wire::TransportResponse>> + Send + 'a;
}

pub(super) struct FullMode;
pub(super) struct H1DirectMode;
pub(super) struct H2DirectMode;

impl SendMode for FullMode {
    fn send<'a>(
        session: &'a Session,
        req: Prepared<'a>,
        protocol: super::Protocol,
    ) -> impl std::future::Future<Output = Result<crate::wire::TransportResponse>> + Send + 'a {
        session.send_with_policy(req, protocol)
    }
}

impl SendMode for H1DirectMode {
    fn send<'a>(
        session: &'a Session,
        req: Prepared<'a>,
        _protocol: super::Protocol,
    ) -> impl std::future::Future<Output = Result<crate::wire::TransportResponse>> + Send + 'a {
        session.send_h1_direct(req)
    }
}

impl SendMode for H2DirectMode {
    fn send<'a>(
        session: &'a Session,
        req: Prepared<'a>,
        _protocol: super::Protocol,
    ) -> impl std::future::Future<Output = Result<crate::wire::TransportResponse>> + Send + 'a {
        session.send_h2_direct(req)
    }
}

impl Session {
    pub(super) async fn execute_inner<M: SendMode>(
        &self,
        mut attempt: DraftBox,
        pre: Option<Box<Journey>>,
    ) -> Result<Response> {
        let answered_init = pre.is_some();
        let (mut journey, first_hop, mut digest) = match pre {
            Some(journey) => (*journey, None, None),
            None => {
                let overrides = attempt.carry.overrides.as_deref_mut();
                let (first_hop, initiator, trusted_origin, digest_auth) = match overrides {
                    Some(o) => (
                        o.first_hop.take(),
                        o.initiator.take(),
                        o.trusted_origin.take(),
                        o.digest_auth.take(),
                    ),
                    None => (None, None, None, None),
                };
                let url = attempt
                    .url
                    .take()
                    .expect("invariant: send stores the prepared URL before the attempt")
                    .into_url();
                let extra_headers = std::mem::take(&mut attempt.headers);
                let journey = Journey::begin(
                    self.hsts_upgrade(&url),
                    attempt.method.clone(),
                    std::mem::take(&mut attempt.body),
                    (!extra_headers.is_empty()).then_some(extra_headers),
                    initiator,
                    self.session_referer(),
                )
                .trusting(trusted_origin);
                let digest = digest_auth.map(|auth| {
                    Box::new(DigestLeg::new(
                        auth,
                        std::sync::Arc::clone(&self.inner.digest_nonces),
                    ))
                });
                (journey, first_hop, digest)
            }
        };
        let response = attempt.response;
        let redirect_policy = attempt
            .carry
            .redirect()
            .unwrap_or(&self.inner.inputs.redirect_policy);
        let request_proxy = attempt.carry.proxy();
        let protocol = attempt
            .carry
            .protocol
            .unwrap_or(self.inner.inputs.protocol_policy);
        let header_order = attempt.carry.header_order();

        let mut pass = None;
        let mut answered = answered_init;
        let mut refreshed = false;
        enum HopProxy {
            Unresolved,
            Direct,
            Proxy(Box<crate::net::ProxyUrl>),
        }
        let mut hop_proxy = match first_hop {
            None => HopProxy::Unresolved,
            Some(None) => HopProxy::Direct,
            Some(Some(p)) => HopProxy::Proxy(Box::new(p)),
        };
        let mut hop_leased: Option<Box<crate::core::proxy_pool::Leased>> = None;
        loop {
            drop(pass.take());
            pass = self.admit_host(&journey.url).await?;

            let proxy = match &hop_proxy {
                HopProxy::Direct => None,
                HopProxy::Proxy(p) => Some(std::borrow::Cow::Borrowed(p.as_ref())),
                HopProxy::Unresolved => {
                    let chosen = if request_proxy.is_none()
                        && let Some(pool) = self.proxy_pool()
                        && let Some(leased) = pool
                            .acquire_session(self, &journey.url, None)
                            .map_err(leg_error(answered))?
                    {
                        let p = leased
                            .session
                            .proxy_for(&journey.url, Some(leased.lease.config()))
                            .map_err(leg_error(answered))?
                            .map(std::borrow::Cow::into_owned);
                        hop_leased = Some(Box::new(leased));
                        p
                    } else {
                        self.proxy_for(&journey.url, request_proxy)
                            .map_err(leg_error(answered))?
                            .map(std::borrow::Cow::into_owned)
                    };
                    hop_proxy = match chosen {
                        Some(p) => HopProxy::Proxy(Box::new(p)),
                        None => HopProxy::Direct,
                    };
                    match &hop_proxy {
                        HopProxy::Proxy(p) => Some(std::borrow::Cow::Borrowed(p.as_ref())),
                        HopProxy::Direct | HopProxy::Unresolved => None,
                    }
                }
            };
            let leg_session = hop_leased.as_ref().map_or(self, |l| &l.session);

            let refresh = leg_session
                .refresh_version(&journey, digest.as_deref())
                .filter(|_| !refreshed);
            let headers = leg_session.leg_headers(&journey, attempt.carry.preset, header_order);
            journey.authorized = None;
            let audit_headers = leg_session.audit_copy(&headers);

            let step_body = std::mem::take(&mut journey.body);
            let replay_body = step_body.try_clone();

            let leg = {
                let prepared = Prepared {
                    method: &journey.method,
                    url: &journey.url,
                    headers,
                    body: step_body,
                    proxy: proxy.as_deref(),
                    response,
                    body_limit: crate::error::BodyLimit::session(
                        attempt.carry.body_rules.max_body_size,
                    ),
                    stale_resend: !attempt.carry.retrying,
                    early_hints: attempt.carry.early_hints(),
                };
                let send = std::pin::pin!(M::send(leg_session, prepared, protocol));
                attempt.deadline.response_header(send).await
            }
            .map_err(leg_error(answered));
            if let Some(leased) = &hop_leased
                && proxy.is_some()
            {
                #[cfg(feature = "scrape")]
                let blocked = leg.as_ref().is_ok_and(|leg| {
                    leg_session
                        .inner
                        .inputs
                        .block_rules
                        .check_parts(leg.status, &leg.headers)
                        .is_some()
                });
                #[cfg(not(feature = "scrape"))]
                let blocked = false;
                let outcome = leg.as_ref().map(|leg| leg.status);
                leased
                    .lease
                    .record_result(outcome, leased.origin.as_ref(), blocked);
            }
            let leg = match leg {
                Ok(leg) => leg,
                Err(mut err) => {
                    if hop_leased.is_some() && err.proxy().is_none() {
                        err.set_proxy(proxy.as_deref().map(|p| p.url().as_str()));
                    }
                    return Err(err);
                }
            };
            answered |= leg.status != http::StatusCode::UNAUTHORIZED;
            journey.timing.add_leg(&leg.timing);

            leg_session.record_response_headers(&leg, &journey.url);

            if leg.status == http::StatusCode::UNAUTHORIZED
                && let Some(version) = refresh
                && let Some(replay_body) = replay_body
            {
                let token = leg_session
                    .inner
                    .inputs
                    .credential
                    .as_ref()
                    .expect("invariant: refresh version requires bearer auth");
                drop(leg);
                Box::pin(self.unless_shut_down(attempt.deadline.total(token.renew(version))))
                    .await?;
                journey.body = replay_body;
                refreshed = true;
                continue;
            }

            let code = leg.status.as_u16();
            let next = Turn {
                code,
                headers: &leg.headers,
                redirect_policy,
            };
            let prev_url = matches!(code, 301 | 302 | 303 | 307 | 308)
                .then(|| std::sync::Arc::clone(&journey.url));
            if next.take(&mut journey, digest.as_deref_mut(), replay_body, |u| {
                self.hsts_upgrade(u)
            })? {
                drop(leg.body);
                if prev_url.is_none_or(|prev| journey.url != prev) {
                    hop_proxy = HopProxy::Unresolved;
                    hop_leased = None;
                }
                continue;
            }

            let mut response = if matches!(leg.body, crate::wire::TransportBody::Streaming(_))
                && !response.keeps_stream(leg.status.as_u16())
            {
                Box::pin(leg_session.assemble_streaming_buffered(
                    leg,
                    journey,
                    audit_headers,
                    attempt.carry.body_rules,
                    &attempt.deadline,
                ))
                .await?
            } else {
                leg_session.assemble_sync_response(
                    leg,
                    journey,
                    audit_headers,
                    response,
                    attempt.carry.body_rules,
                    &attempt.deadline,
                )?
            };
            if hop_leased.is_some() {
                response.set_proxy(proxy.as_deref().map(|p| p.url().as_str()));
            }
            if let ResponseBody::Streaming(body) = &mut response.parts.body {
                body.hold(pass.take());
            }
            return Ok(response);
        }
    }

    pub(crate) fn download_keys(
        &self,
        url: &Url,
        headers: &crate::core::headers::HeaderList,
    ) -> Result<([u8; 32], Option<[u8; 32]>)> {
        let headers: Vec<_> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes()))
            .collect();
        let current = hash_download_key(url.as_str(), &headers, self.profile_id())?;
        let legacy = self
            .legacy_profile_id()
            .map(|id| hash_download_key(url.as_str(), &headers, Some(id)))
            .transpose()?;
        Ok((current, legacy))
    }

    fn session_referer(&self) -> Option<&str> {
        self.inner
            .default_headers
            .iter()
            .rfind(|(k, _)| k.eq_ignore_ascii_case("referer"))
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    }
}

fn hash_download_key(
    url: &str,
    headers: &[(&str, &[u8])],
    profile_id: Option<String>,
) -> Result<[u8; 32]> {
    let bytes = serde_json::to_vec(&(url, headers, profile_id)).map_err(Error::from_json)?;
    Ok(crate::util::crypto::sha256(&bytes))
}

pub(super) struct RequestContext<'a> {
    pub(super) origin: &'a str,
    pub(super) origin_downgrade: bool,
    pub(super) referer: &'a str,
    pub(super) initiated: bool,
    pub(super) site: SiteContext<'a>,
}

pub(in crate::core::session) struct SiteContext<'a> {
    pub(in crate::core::session) fetch_site: FetchSite,
    pub(in crate::core::session) initiator: Option<&'a Url>,
    pub(in crate::core::session) chain: &'a [Url],
}

fn fetch_site_for(initiator: Option<&Url>, chain: &[Url], current: &Url) -> FetchSite {
    let Some(initiator) = initiator else {
        return FetchSite::CrossSite;
    };
    FetchSite::across(initiator, chain.iter().chain(std::iter::once(current)))
}

fn leg_error(answered: bool) -> impl Fn(Error) -> Error {
    move |err| if answered { err.after_response() } else { err }
}

pub(crate) fn referer_for<'a>(
    prev: Option<&'a str>,
    current: &Url,
    current_origin: &str,
) -> Cow<'a, str> {
    let Some(prev) = prev else {
        return Cow::Owned(format!("{current_origin}/"));
    };
    if prev.strip_suffix('/') == Some(current_origin) {
        return Cow::Borrowed(prev);
    }
    let Ok(parsed) = Url::parse(prev) else {
        return Cow::Owned(format!("{current_origin}/"));
    };
    if Origin::downgrades(&parsed, current) {
        return Cow::Borrowed("");
    }
    let origin = Origin::ascii(&parsed);
    if origin != current_origin {
        return Cow::Owned(format!("{origin}/"));
    }
    let mut parsed = without_userinfo(parsed);
    parsed.set_fragment(None);
    Cow::Owned(parsed.to_string())
}

#[cfg(all(test, feature = "http3"))]
mod alt_svc_tests;
#[cfg(test)]
mod redact_tests;
#[cfg(test)]
mod referer_tests;
#[cfg(test)]
mod reorder_tests;

struct Turn<'a> {
    code: u16,
    headers: &'a crate::wire::Fields,
    redirect_policy: &'a Redirect,
}

impl Turn<'_> {
    fn take(
        &self,
        journey: &mut Journey,
        digest: Option<&mut DigestLeg>,
        replay_body: Option<Body>,
        upgrade: impl Fn(&std::sync::Arc<Url>) -> std::sync::Arc<Url>,
    ) -> Result<bool> {
        if is_redirect_status(self.code)
            && let Some(location) = redirect_target(self.code, self.headers.map())
            && let Some(hop) = journey.approved_hop(self.redirect_policy, self.code, &location)
        {
            journey.follow(hop, self.code, &location, replay_body, upgrade)?;
            self.redirect_policy.check_hops(journey.chain.len())?;
            if let Some(digest) = digest {
                journey.authorized = digest.next_hop(journey)?;
            }
            return Ok(true);
        }
        if self.code == 401
            && let Some(digest) = digest
            && let Some(authorized) = digest.answer(journey, self.headers.map())?
        {
            journey.body = replay_body.ok_or_else(unreplayable_body)?;
            journey.authorized = Some(authorized);
            return Ok(true);
        }
        Ok(false)
    }
}
