#[cfg(feature = "doh")]
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "doh")]
use crate::core::doh::{DohResolver, MAX_DOH_RESPONSE_BYTES};
#[cfg(feature = "doh")]
use crate::core::proxy_pool::ProxyPool;
#[cfg(feature = "doh")]
use crate::core::{Proxy, Redirect, Session};
use crate::core::Protocol;
use crate::error::{Error, Result};
#[cfg(feature = "doh")]
use crate::net::Resolver;
use crate::net::{Dialer, DnsConfig, SocketOptions};
use crate::pool::Io;
use crate::pool::{Pool, PoolConfig};
use crate::profile::BrowserProfile;
use crate::profile::TcpProfile;
use crate::tls::FingerprintConnector;
use crate::tls::trust::Tls;

use super::SessionBuilder;

#[cfg(feature = "doh")]
pub(super) type DohHandle = Option<Arc<DohResolver>>;
#[cfg(not(feature = "doh"))]
pub(super) type DohHandle = ();

/// Every builder setting the connection pool and its connector are built from.
pub(super) struct PoolInputs<'a> {
    pool: PoolConfig,
    io: Io,
    connect_timeout: Option<Duration>,
    tls: &'a Tls,
    dns: &'a DnsConfig,
    #[cfg(feature = "doh")]
    doh: Option<&'a url::Url>,
    #[cfg(feature = "doh")]
    proxy: &'a Proxy,
    #[cfg(feature = "doh")]
    proxy_pool: Option<&'a ProxyPool>,
    socket: &'a SocketOptions,
    tcp: Option<&'a TcpProfile>,
    protocol: Protocol,
}

impl PartialEq for PoolInputs<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.pool == other.pool
            && self.io == other.io
            && self.connect_timeout == other.connect_timeout
            && self.tls == other.tls
            && self.dns == other.dns
            && self.doh_eq(other)
            && self.socket == other.socket
            && self.tcp == other.tcp
            && self.protocol == other.protocol
    }
}

impl PoolInputs<'_> {
    #[cfg(feature = "doh")]
    fn doh_eq(&self, other: &Self) -> bool {
        self.doh == other.doh
            && (self.doh.is_none()
                || (self.proxy.same_for_doh(other.proxy)
                    && match (self.proxy_pool, other.proxy_pool) {
                        (Some(a), Some(b)) => a.same_for_doh(b),
                        (None, None) => true,
                        _ => false,
                    }))
    }

    #[cfg(not(feature = "doh"))]
    fn doh_eq(&self, _other: &Self) -> bool {
        true
    }

    #[cfg(feature = "doh")]
    fn build_doh(&self, endpoint: &url::Url) -> Result<Arc<DohResolver>> {
        let mut trust = self.tls.clone();
        trust.clear_origin_identity();
        let proxy = match self.proxy_pool {
            Some(pool) => Proxy::pooled(pool.for_doh()),
            None => self.proxy.clone(),
        };
        let mut builder = Session::builder()
            .tls(trust)
            .proxy(proxy)
            .cookies(None)
            .max_body_size(MAX_DOH_RESPONSE_BYTES)
            .redirect(Redirect::none());
        #[cfg(feature = "cache")]
        {
            builder = builder.cache(None);
        }
        let mut socket = self.socket.clone();
        #[cfg(unix)]
        {
            socket.unix_socket = None;
        }
        builder = builder.with_socket_options(socket);
        builder = builder.timeout(
            crate::deadline::Timeout::new()
                .connect(self.connect_timeout)
                .total(self.connect_timeout),
        );
        for (host, addrs) in self.dns.overrides() {
            builder = builder.resolve(host, addrs.iter().copied());
        }
        let client = builder.build()?;
        Ok(Arc::new(DohResolver::new(endpoint.clone(), client)))
    }

    pub(super) fn connector(
        &self,
        profile: &BrowserProfile,
        tcp_profile: &TcpProfile,
    ) -> Result<(FingerprintConnector, DohHandle)> {
        let tls_trust = if self.tls.accepts_invalid_certs() {
            self.tls.clone().system_roots(false)
        } else {
            self.tls.clone()
        };
        #[cfg(feature = "doh")]
        let (doh, base) = {
            let doh = match self.doh {
                Some(endpoint) => Some(self.build_doh(endpoint)?),
                None => None,
            };
            let base = doh.as_ref().map(|d| Arc::clone(d) as Arc<dyn Resolver>);
            (doh, base)
        };
        #[cfg(not(feature = "doh"))]
        let (doh, base) = ((), None);
        let dialer = Dialer::new(tcp_profile.clone())
            .with_resolver(self.dns.clone().into_resolver_with(base))
            .with_socket(self.socket.clone());
        let mut fp =
            FingerprintConnector::with_dialer(profile, dialer, &tls_trust).map_err(Error::from)?;
        if let Some(connect_timeout) = self.connect_timeout {
            fp = fp.with_connect_timeout(connect_timeout);
        }
        Ok((fp, doh))
    }

    pub(super) fn pool(&self, impersonates: bool) -> Pool {
        Pool::from_config(self.pool, self.io, impersonates)
    }
}

impl SessionBuilder {
    pub(super) fn pool_inputs(&self) -> PoolInputs<'_> {
        let mut pool = self.pool_config;
        pool.max_h1_pending_per_host = self.host_limits.h1_pending_limit();
        PoolInputs {
            pool,
            io: pool.io(self.timeouts.read_limit().or(self.timeouts.total_limit())),
            connect_timeout: self.timeouts.connect_limit(),
            tls: &self.tls_trust,
            dns: &self.dns_config,
            #[cfg(feature = "doh")]
            doh: self.doh_endpoint.as_ref(),
            #[cfg(feature = "doh")]
            proxy: &self.proxy_config,
            #[cfg(feature = "doh")]
            proxy_pool: self.proxy_pool.as_ref(),
            socket: &self.socket_config,
            tcp: self.tcp_profile.as_ref(),
            protocol: self.protocol_policy,
        }
    }

    pub(super) fn resolve_tcp_profile(&self) -> TcpProfile {
        self.tcp_profile.clone().unwrap_or_else(|| {
            let mut tcp = self.platform.tcp_profile();
            if !self.impersonates() {
                tcp.mss = 0;
                tcp.window_size = 0;
                tcp.window_scale = 0;
            }
            tcp
        })
    }
}
