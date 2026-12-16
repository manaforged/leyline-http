use std::future::Future;

use http::Method;

use crate::cookie::Jar;
use crate::profile::Browser;

use super::{Session, SessionBuilder};
#[cfg(feature = "scrape")]
use crate::core::Redirect;
use crate::core::config::HostPass;
use crate::core::into_url::IntoUrl;
use crate::core::request::RequestBuilder;
use crate::core::response::Response;
use crate::error::Result;
use crate::net::ProxyUrl;
use crate::wire::Body;

impl Session {
    /// Returns a `SessionBuilder` with default settings.
    pub fn builder() -> SessionBuilder {
        SessionBuilder::new()
    }

    /// Returns a session built with default settings.
    pub fn new() -> Self {
        Self::builder().into_builtin()
    }

    /// Returns a new `Tab` on this session with no page open.
    pub fn tab(&self) -> crate::core::Tab {
        crate::core::Tab::new(self.clone())
    }

    /// Returns the session cookie jar (ignored by requests and `save` when `SessionBuilder::cookies(None)` was set).
    pub fn cookies(&self) -> &Jar {
        self.inner.inputs.jar()
    }

    pub(crate) fn proxy_url(&self) -> Option<ProxyUrl> {
        self.inner.inputs.proxy_config.primary_url().cloned()
    }

    /// Returns the primary proxy URL with its credentials masked.
    #[must_use]
    pub fn proxy(&self) -> Option<&url::Url> {
        self.inner.proxy_shown.as_ref()
    }

    fn proxy_summary(&self) -> Option<String> {
        self.inner.inputs.proxy_config.summary(self.proxy_pool())
    }

    pub(crate) fn base_url(&self) -> Option<&url::Url> {
        self.inner.inputs.base_url.as_ref()
    }

    pub(super) fn changed(&self, change: impl FnOnce(&mut super::SessionInner)) -> Self {
        let mut s = self.clone();
        change(std::sync::Arc::make_mut(&mut s.inner));
        s
    }

    /// Returns the session's current pool, per-host, and per-proxy counters.
    #[must_use]
    pub fn stats(&self) -> crate::core::Stats {
        crate::core::Stats::new(
            self.inner.pool.stats(),
            self.inner.host_limits.stats(),
            self.inner
                .inputs
                .proxy_pool
                .as_ref()
                .map(crate::core::proxy_pool::ProxyPool::stats)
                .unwrap_or_default(),
        )
    }

    #[cfg(feature = "html")]
    pub(crate) fn host_limits(&self) -> &crate::core::config::HostGates {
        &self.inner.host_limits
    }

    pub(crate) fn per_core(&self) -> Self {
        let mut session = self.clone();
        let inner = std::sync::Arc::make_mut(&mut session.inner);
        inner.pool = std::sync::Arc::new(self.inner.pool.sibling());
        inner.shutdown = std::sync::Arc::default();
        inner.writers = std::sync::Arc::default();
        #[cfg(feature = "doh")]
        let base = {
            inner.doh = self
                .inner
                .doh
                .as_ref()
                .map(|doh| std::sync::Arc::new(doh.per_core()));
            inner
                .doh
                .as_ref()
                .map(|doh| std::sync::Arc::clone(doh) as std::sync::Arc<dyn crate::net::Resolver>)
        };
        #[cfg(not(feature = "doh"))]
        let base = None;
        let resolver = inner.inputs.dns_config.clone().into_resolver_with(base);
        inner.connector = inner.connector.clone().with_resolver(resolver);
        session
    }

    #[cfg(feature = "html")]
    pub(crate) fn upgraded(&self, url: &url::Url) -> url::Url {
        url::Url::clone(&self.hsts_upgrade(&std::sync::Arc::new(url.clone())))
    }

    #[cfg(feature = "html")]
    pub(crate) fn for_crawl(
        &self,
        gates: crate::core::config::HostGates,
        max_body: Option<usize>,
        redirect: Redirect,
    ) -> Self {
        self.changed(|inner| {
            inner.extra_gates = Some(gates);
            if let Some(bytes) = max_body {
                inner.inputs.compression.set_max_body_size(bytes);
            }
            inner.inputs.redirect_policy = redirect;
        })
    }

    pub(crate) fn admit_host(
        &self,
        url: &url::Url,
    ) -> impl Future<Output = Result<Option<HostPass>>> {
        self.inner
            .host_limits
            .admit_with(self.inner.extra_gates.as_ref(), url)
    }

    #[inline]
    pub(crate) fn has_no_host_limits(&self) -> bool {
        self.inner.host_limits.is_unlimited()
            && self
                .inner
                .extra_gates
                .as_ref()
                .is_none_or(crate::core::config::HostGates::is_unlimited)
    }

    pub(crate) fn observe_host(
        &self,
        url: &url::Url,
        status: http::StatusCode,
        wait: impl Fn() -> Option<std::time::Duration>,
    ) {
        for gates in std::iter::once(&self.inner.host_limits).chain(&self.inner.extra_gates) {
            gates.observe(url, status, &wait);
        }
    }

    pub(crate) fn is_not_audited(&self) -> bool {
        #[cfg(feature = "scrape")]
        {
            self.inner.audit_tls.is_none()
        }
        #[cfg(not(feature = "scrape"))]
        {
            true
        }
    }

    pub(crate) fn proxy_pool(&self) -> Option<&crate::core::proxy_pool::ProxyPool> {
        self.inner.inputs.proxy_pool.as_ref()
    }

    pub(crate) fn has_no_proxy_rules(&self) -> bool {
        self.inner.inputs.proxy_config.rules().is_empty()
            && !self.inner.inputs.proxy_config.is_custom()
            && !self.inner.inputs.proxy_config.rejects()
            && self.inner.inputs.proxy_pool.is_none()
    }

    pub(crate) fn without_proxy_pool(&self) -> Self {
        self.changed(|inner| {
            inner.inputs.proxy_pool = None;
        })
    }

    pub(crate) fn share_shutdown(&self, base: &Self) -> Self {
        self.changed(|inner| {
            inner.shutdown = std::sync::Arc::clone(&base.inner.shutdown);
        })
    }

    pub(crate) fn downgrade(&self) -> std::sync::Weak<super::SessionInner> {
        std::sync::Arc::downgrade(&self.inner)
    }

    pub(crate) fn upgrade(weak: &std::sync::Weak<super::SessionInner>) -> Option<Self> {
        weak.upgrade().map(|inner| Self { inner })
    }

    pub(crate) fn is_inner(&self, weak: &std::sync::Weak<super::SessionInner>) -> bool {
        std::ptr::eq(weak.as_ptr(), std::sync::Arc::as_ptr(&self.inner))
    }

    pub(crate) fn impersonates(&self) -> bool {
        self.inner.impersonates
    }

    pub(crate) fn default_retry(&self) -> &crate::core::retry::Retry {
        &self.inner.inputs.default_retry
    }

    #[cfg(feature = "scrape")]
    pub(crate) fn redirect_policy(&self) -> &Redirect {
        &self.inner.inputs.redirect_policy
    }

    #[cfg(feature = "html")]
    pub(crate) fn max_connections(&self) -> usize {
        self.inner.inputs.pool_config.max_connections
    }

    pub(crate) fn body_rules(&self) -> crate::core::BodyRules {
        self.inner.inputs.compression
    }

    /// Opens a pooled TCP/HTTP connection to `url` ahead of the first request; a no-op for HTTP/3-only or proxy-pool sessions.
    pub async fn preconnect(&self, url: impl IntoUrl) -> Result<()> {
        let url = url.into_url_with_base(self.base_url())?;
        let url = self.hsts_upgrade(&std::sync::Arc::new(url));
        self.check_https_only(&url)?;
        self.unless_shut_down(self.warm((*url).clone())).await
    }

    async fn warm(&self, url: url::Url) -> Result<()> {
        if self.proxy_pool().is_some() {
            return Ok(());
        }
        let Some(route) = self.inner.inputs.protocol_policy.tcp_route() else {
            return Ok(());
        };
        let scheme = crate::wire::Scheme::of(&url)
            .ok_or_else(|| crate::error::Error::config("unsupported URL scheme"))?;
        if route == crate::pool::Route::Http2 && scheme != crate::wire::Scheme::Https {
            return Err(crate::error::Error::config(
                "HTTP/2 requires an https:// URL",
            ));
        }
        let (host, port) = crate::wire::host_port(&url)?;
        let proxy = self.proxy_for(&url, None)?;
        if route == crate::pool::Route::Http1 || scheme != crate::wire::Scheme::Https {
            return crate::pool::h1::warm_h1(
                &self.inner.pool,
                &self.inner.connector,
                scheme,
                host,
                port,
                proxy.as_deref(),
                None,
            )
            .await;
        }
        match crate::pool::checkout_handle(
            &self.inner.pool,
            &self.inner.connector,
            &self.inner.h2_config,
            host,
            port,
            proxy.as_deref(),
        )
        .await
        {
            Ok(Some(_)) => Ok(()),
            Err(err)
                if route == crate::pool::Route::Http2
                    || err.cause() != crate::error::Kind::Http2 =>
            {
                Err(err)
            }
            Ok(None) if route == crate::pool::Route::Http2 => {
                Err(crate::error::Error::new(crate::error::Kind::Http2)
                    .with_message("origin does not support HTTP/2"))
            }
            Ok(None) | Err(_) => {
                crate::pool::h1::warm_h1(
                    &self.inner.pool,
                    &self.inner.connector,
                    scheme,
                    host,
                    port,
                    proxy.as_deref(),
                    Some(&self.inner.h2_config),
                )
                .await
            }
        }
    }

    /// Returns a request builder for `method` and `url`.
    pub fn request(&self, method: Method, url: impl IntoUrl) -> RequestBuilder {
        RequestBuilder::from_url(self, method, url)
    }

    /// Sends an `http::Request` and applies the request options found in its extensions.
    pub async fn execute(&self, req: http::Request<Body>) -> Result<Response> {
        self.request_from(req).send().await
    }

    /// Returns a request builder for an `http::Request` with an absolute URL, applying a `RequestKind`, `Timeout`, `Retry`, `Redirect`, `Proxy` or `Protocol` found in its extensions and ignoring `http::Request::version`, whose default cannot be told from an explicit HTTP/1.1.
    pub fn request_from(&self, req: http::Request<Body>) -> RequestBuilder {
        RequestBuilder::from_http(self, req)
    }

    pub(crate) fn stores_cookies(&self) -> bool {
        self.inner.inputs.stores_cookies
    }

    pub(crate) fn before_send(&self) -> Option<&super::BeforeSend> {
        self.inner.inputs.before_send.as_ref()
    }

    /// Returns a `GET` request builder for `url`.
    pub fn get(&self, url: impl IntoUrl) -> RequestBuilder {
        RequestBuilder::from_url(self, Method::GET, url)
    }

    /// Returns a `POST` request builder for `url`.
    pub fn post(&self, url: impl IntoUrl) -> RequestBuilder {
        RequestBuilder::from_url(self, Method::POST, url)
    }

    /// Returns a `PUT` request builder for `url`.
    pub fn put(&self, url: impl IntoUrl) -> RequestBuilder {
        RequestBuilder::from_url(self, Method::PUT, url)
    }

    /// Returns a `PATCH` request builder for `url`.
    pub fn patch(&self, url: impl IntoUrl) -> RequestBuilder {
        RequestBuilder::from_url(self, Method::PATCH, url)
    }

    /// Returns a `DELETE` request builder for `url`.
    pub fn delete(&self, url: impl IntoUrl) -> RequestBuilder {
        RequestBuilder::from_url(self, Method::DELETE, url)
    }

    /// Returns a `HEAD` request builder for `url`.
    pub fn head(&self, url: impl IntoUrl) -> RequestBuilder {
        RequestBuilder::from_url(self, Method::HEAD, url)
    }
}

pub(super) fn base_url(url: impl IntoUrl) -> Result<url::Url> {
    let url = url.into_url()?;
    if url.cannot_be_a_base() {
        return Err(crate::error::Error::config(format!(
            "base URL {url} cannot be a base"
        )));
    }
    Ok(url)
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("Session");
        debug
            .field(
                "browser",
                &self
                    .inner
                    .browser
                    .map(|b| b.branded(self.inner.inputs.brand)),
            )
            .field("platform", &self.inner.platform)
            .field("proxy", &self.proxy_summary())
            .field("timeout", &self.inner.inputs.timeouts.total_limit())
            .field("protocol_policy", &self.inner.inputs.protocol_policy);
        #[cfg(feature = "scrape")]
        if let Some(audit) = &self.inner.audit_tls {
            debug.field("ja4", &audit.tcp().ja4());
        }
        debug.finish()
    }
}

impl std::fmt::Display for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self.inner.browser {
            Some(browser) => browser.to_string(),
            None if self.inner.impersonates => self.inner.profile.meta.name.clone(),
            None => "bare".to_string(),
        };
        let proxy = match self.proxy_summary() {
            _ if self.inner.inputs.proxy_config.rejects() => "rejected".into(),
            Some(summary) => summary,
            None => "none".into(),
        };
        write!(
            f,
            "Session({label}, {}, proxy={proxy})",
            self.inner.platform
        )
    }
}

impl From<Browser> for Session {
    fn from(browser: Browser) -> Self {
        Self::builder().identity(browser).into_builtin()
    }
}
