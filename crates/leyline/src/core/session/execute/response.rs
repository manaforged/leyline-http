use std::sync::Arc;
use std::time::SystemTime;

use url::Url;

use super::journey::Journey;
use crate::core::BodyRules;
use crate::core::decompress::{buffer_and_strip, decompress_and_strip};
use crate::core::response::Response;
use crate::core::saved::{ConnectionState, StateParts};
use crate::core::session::Session;
use crate::deadline::Deadline;
use crate::error::{BodyLimit, Result};
use crate::util::since_epoch;
use crate::wire::Fields;
use crate::wire::{ResponseMode, TransportResponse};

impl Session {
    pub(in crate::core::session) fn store_cookies(
        &self,
        resp_headers: &http::HeaderMap,
        url: &Url,
    ) {
        if !self.stores_cookies() {
            return;
        }
        let set_cookies: Vec<&str> = resp_headers
            .get_all(http::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if !set_cookies.is_empty() {
            self.inner
                .inputs
                .jar()
                .store_response_cookies(set_cookies.as_slice(), url);
        }
    }

    #[must_use]
    pub(crate) fn connection_state(&self) -> ConnectionState {
        let now = SystemTime::now();
        ConnectionState::from_parts(StateParts {
            tls_sessions: self
                .inner
                .connector
                .session_cache()
                .export(since_epoch(now).as_secs()),
            #[cfg(feature = "http3")]
            alt_svc: self.inner.pool.alt_svc_entries(),
            #[cfg(not(feature = "http3"))]
            alt_svc: Vec::new(),
            hsts: self.inner.hsts.export(now),
        })
    }

    pub(crate) fn restore(&self, state: &ConnectionState) {
        self.restore_state(&state.parts());
    }

    pub(crate) fn restore_state(&self, parts: &StateParts) {
        let now = SystemTime::now();
        self.inner
            .connector
            .session_cache()
            .import(&parts.tls_sessions, since_epoch(now).as_secs());
        #[cfg(feature = "http3")]
        self.inner.pool.restore_alt_svc(&parts.alt_svc);
        self.inner.hsts.import(&parts.hsts, now);
    }

    pub(super) fn note_hsts(&self, url: &Url, resp_headers: &http::HeaderMap) {
        if self.inner.inputs.tls_trust.accepts_invalid_certs()
            || self.inner.inputs.tls_trust.accepts_invalid_hostnames()
        {
            return;
        }
        let values: Vec<&str> = resp_headers
            .get_all(http::header::STRICT_TRANSPORT_SECURITY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if !values.is_empty() {
            self.inner.hsts.note(url, &values, SystemTime::now());
        }
    }

    pub(crate) fn hsts_upgrade(&self, url: &Arc<Url>) -> Arc<Url> {
        self.inner
            .hsts
            .upgrade(url)
            .map_or_else(|| Arc::clone(url), Arc::new)
    }

    #[cfg(feature = "http3")]
    pub(super) fn note_alt_svc(&self, url: &Url, resp_headers: &http::HeaderMap) {
        let owned: Vec<std::borrow::Cow<'_, str>> = resp_headers
            .get_all(http::header::ALT_SVC)
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()))
            .collect();
        if owned.is_empty() {
            return;
        }
        let fields: Vec<&str> = owned.iter().map(std::borrow::Cow::as_ref).collect();
        let age = resp_headers
            .get_all(http::header::AGE)
            .iter()
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| crate::util::delta_seconds(v.split(',').next().unwrap_or_default()))
            .map_or(std::time::Duration::ZERO, std::time::Duration::from_secs);
        if let Ok((host, port)) = crate::wire::host_port(url) {
            self.inner.pool.note_alt_svc(host, port, &fields, age);
        }
    }

    pub(super) fn record_response_headers_target(
        &self,
        leg: &TransportResponse,
        target: &crate::core::into_url::TargetUrl,
    ) {
        let seen = leg.headers.seen();
        if seen.cookies || seen.hsts || seen.alt_svc {
            self.record_response_headers(leg, &target.to_url());
        }
    }

    pub(super) fn record_response_headers(&self, leg: &TransportResponse, url: &Url) {
        let seen = leg.headers.seen();
        if seen.cookies {
            self.store_cookies(leg.headers.map(), url);
        }
        if seen.hsts {
            self.note_hsts(url, leg.headers.map());
        }
        #[cfg(feature = "http3")]
        if seen.alt_svc {
            self.note_alt_svc(url, leg.headers.map());
        }
        #[cfg(not(feature = "http3"))]
        let _ = seen.alt_svc;
    }

    #[inline]
    pub(super) fn assemble_fast_response(
        &self,
        leg: TransportResponse,
        url: crate::core::into_url::TargetUrl,
        rules: BodyRules,
        deadline: &Deadline,
    ) -> Result<Response> {
        let TransportResponse {
            status,
            headers,
            trailers,
            body,
            version,
            tls,
            timing: leg_timing,
        } = leg;
        let (body, headers) = self.finalize_sync_body(body, headers, false, &rules, deadline)?;
        let mut timing = crate::wire::ResponseTiming::accumulator();
        timing.add_leg(&leg_timing);
        let extras = trailers.map(|trailers| {
            Box::new(crate::core::response::ResponseExtras {
                trailers: Some(trailers),
                ..Default::default()
            })
        });
        let response = Response::from_parts(crate::core::response::Parts {
            status,
            headers,
            body,
            url,
            url_cache: std::sync::OnceLock::new(),
            version,
            tls,
            compression: rules,
            timing,
            attempts: 1,
            extras,
        });
        Ok(self.with_block(response))
    }

    #[cfg(feature = "scrape")]
    fn with_block(&self, mut response: Response) -> Response {
        if let Some(block) = self.inner.inputs.block_rules.check(&response) {
            response.set_block(block);
        }
        response
    }

    #[cfg(not(feature = "scrape"))]
    fn with_block(&self, response: Response) -> Response {
        response
    }

    pub(super) fn assemble_sync_response(
        &self,
        leg: TransportResponse,
        journey: Journey,
        audit_headers: Vec<(String, String)>,
        response: ResponseMode,
        rules: BodyRules,
        deadline: &Deadline,
    ) -> Result<Response> {
        let TransportResponse {
            status,
            headers,
            trailers,
            body,
            version,
            tls,
            ..
        } = leg;
        let keep_stream = response.keeps_stream(status.as_u16());
        let (body, headers) =
            self.finalize_sync_body(body, headers, keep_stream, &rules, deadline)?;
        Ok(self.build_response(
            status,
            headers,
            trailers,
            body,
            version,
            tls,
            journey,
            audit_headers,
            rules,
        ))
    }

    #[cold]
    pub(super) async fn assemble_streaming_buffered(
        &self,
        leg: TransportResponse,
        journey: Journey,
        audit_headers: Vec<(String, String)>,
        rules: BodyRules,
        deadline: &Deadline,
    ) -> Result<Response> {
        let TransportResponse {
            status,
            headers,
            trailers,
            body,
            version,
            tls,
            ..
        } = leg;
        let crate::wire::TransportBody::Streaming(channel) = body else {
            unreachable!("caller checked Streaming body");
        };
        let (body, headers) = self
            .buffer_streaming_body(channel, headers, &rules, deadline)
            .await?;
        Ok(self.build_response(
            status,
            headers,
            trailers,
            body,
            version,
            tls,
            journey,
            audit_headers,
            rules,
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "flat response fields on the sync fast path"
    )]
    fn build_response(
        &self,
        status: http::StatusCode,
        headers: Fields,
        trailers: Option<Box<http::HeaderMap>>,
        body: crate::core::response::ResponseBody,
        version: http::Version,
        tls: Option<crate::wire::TlsInfo>,
        journey: Journey,
        mut audit_headers: Vec<(String, String)>,
        rules: BodyRules,
    ) -> Response {
        #[cfg(feature = "scrape")]
        let audited = self.inner.audit_tls.is_some();
        #[cfg(not(feature = "scrape"))]
        let audited = false;
        if !audit_headers.is_empty() {
            audit_headers.retain(|(name, value)| crate::wire::sent_on(version, name, value));
        }
        let has_extras =
            trailers.is_some() || !journey.chain.is_empty() || !audit_headers.is_empty() || audited;
        let extras = has_extras.then(|| {
            Box::new(crate::core::response::ResponseExtras {
                trailers,
                redirect_chain: journey.chain,
                request_headers: audit_headers,
                #[cfg(feature = "scrape")]
                request_method: audited.then_some(journey.method),
                #[cfg(feature = "scrape")]
                audit_tls: self.inner.audit_tls.clone(),
                ..Default::default()
            })
        });
        let response = Response::from_parts(crate::core::response::Parts {
            status,
            headers,
            body,
            url: journey.url.into(),
            url_cache: std::sync::OnceLock::new(),
            version,
            tls,
            compression: rules,
            timing: journey.timing,
            attempts: 1,
            extras,
        });
        self.with_block(response)
    }

    #[cold]
    async fn buffer_streaming_body(
        &self,
        channel: crate::wire::BodyChannel,
        resp_headers: Fields,
        rules: &BodyRules,
        deadline: &Deadline,
    ) -> Result<(crate::core::response::ResponseBody, Fields)> {
        let mut bs = crate::core::body_stream::BodyStream::from(channel);
        bs.set_read_timeout(deadline.read());
        bs.set_body_timeout(deadline.body());
        let (buf, resp_headers) = buffer_and_strip(bs, resp_headers.into_map(), rules).await?;
        Ok((
            crate::core::response::ResponseBody::Buffered(bytes::Bytes::from(buf)),
            resp_headers.into(),
        ))
    }

    #[inline]
    fn finalize_sync_body(
        &self,
        resp_body_shape: crate::wire::TransportBody,
        resp_headers: Fields,
        keep_stream: bool,
        rules: &BodyRules,
        deadline: &Deadline,
    ) -> Result<(crate::core::response::ResponseBody, Fields)> {
        if let crate::wire::TransportBody::Buffered(buf) = resp_body_shape {
            BodyLimit::session(rules.max_body_size)
                .admit(0, buf.len())
                .map_err(BodyLimit::error)?;
            if !keep_stream && !resp_headers.seen().encoded {
                return Ok((
                    crate::core::response::ResponseBody::Buffered(buf),
                    resp_headers,
                ));
            }
            return self.finalize_sync_body_slow(
                crate::wire::TransportBody::Buffered(buf),
                resp_headers,
                keep_stream,
                rules,
                deadline,
            );
        }
        self.finalize_sync_body_slow(resp_body_shape, resp_headers, keep_stream, rules, deadline)
    }

    #[cold]
    fn finalize_sync_body_slow(
        &self,
        resp_body_shape: crate::wire::TransportBody,
        resp_headers: Fields,
        keep_stream: bool,
        rules: &BodyRules,
        deadline: &Deadline,
    ) -> Result<(crate::core::response::ResponseBody, Fields)> {
        Ok(match resp_body_shape {
            crate::wire::TransportBody::Streaming(channel) => {
                let mut bs = Box::new(crate::core::body_stream::BodyStream::from(channel));
                bs.set_read_timeout(deadline.read());
                bs.set_body_timeout(deadline.body());
                bs.stop_on(&self.inner.shutdown);
                bs.watch_end();
                (
                    crate::core::response::ResponseBody::Streaming(bs),
                    resp_headers,
                )
            }
            crate::wire::TransportBody::Buffered(buf) => {
                if keep_stream {
                    let mut bs = crate::core::body_stream::BodyStream::from_bytes(buf);
                    bs.stop_on(&self.inner.shutdown);
                    bs.watch_end();
                    (
                        crate::core::response::ResponseBody::Streaming(Box::new(bs)),
                        resp_headers,
                    )
                } else {
                    let (buf, resp_headers) =
                        decompress_and_strip(buf.to_vec(), resp_headers.into_map(), rules)?;
                    (
                        crate::core::response::ResponseBody::Buffered(bytes::Bytes::from(buf)),
                        resp_headers.into(),
                    )
                }
            }
        })
    }
}
