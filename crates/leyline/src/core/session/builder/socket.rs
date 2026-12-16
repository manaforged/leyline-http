use std::net::IpAddr;
#[cfg(unix)]
use std::path::Path;
use std::time::Duration;

use super::SessionBuilder;
use crate::net::{HappyEyeballs, SocketOptions};

impl SessionBuilder {
    #[cfg(feature = "doh")]
    pub(super) fn with_socket_options(mut self, options: SocketOptions) -> Self {
        self.socket_config = options;
        self
    }

    fn update_socket(mut self, f: impl FnOnce(&mut SocketOptions)) -> Self {
        f(&mut self.socket_config);
        self
    }

    fn update_happy_eyeballs(self, f: impl FnOnce(&mut HappyEyeballs)) -> Self {
        self.update_socket(|s| f(s.happy_eyeballs.get_or_insert_with(HappyEyeballs::default)))
    }

    /// Binds new connections of the address's family to a local address, or clears both families with `None`.
    pub fn local_address(self, addr: impl Into<Option<IpAddr>>) -> Self {
        let addr = addr.into();
        self.update_socket(|s| match addr {
            Some(IpAddr::V4(ip)) => s.local_ipv4 = Some(ip),
            Some(IpAddr::V6(ip)) => s.local_ipv6 = Some(ip),
            None => {
                s.local_ipv4 = None;
                s.local_ipv6 = None;
            }
        })
    }

    /// Binds new sockets to the named network interface (Linux, Android, Fuchsia, and Apple platforms), such as `"eth0"` or `"lo0"`.
    pub fn interface(self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.update_socket(|s| s.interface = Some(name))
    }

    /// Routes all HTTP and HTTPS connections for this session over a Unix domain socket at `path`.
    #[cfg(unix)]
    #[cfg_attr(docsrs, doc(cfg(unix)))]
    pub fn unix_socket(self, path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        self.update_socket(|s| s.unix_socket = Some(path))
    }

    /// Sets `TCP_NODELAY` on new sockets; the default leaves the OS setting.
    pub fn tcp_nodelay(self, on: impl Into<Option<bool>>) -> Self {
        self.update_socket(|s| s.tcp_nodelay = on.into())
    }

    /// Sets `TCP_QUICKACK` on new sockets and re-arms it after reads when enabled (Linux); the default leaves the OS setting.
    pub fn tcp_quickack(self, on: impl Into<Option<bool>>) -> Self {
        self.update_socket(|s| s.tcp_quickack = on.into())
    }

    /// Sets `SO_BUSY_POLL` on new sockets in microseconds (Linux); the default leaves the OS setting.
    pub fn tcp_busy_poll(mut self, d: impl Into<Option<Duration>>) -> Self {
        let dur = d.into();
        if let Some(val) = dur
            && SocketOptions::busy_poll_micros(val).is_none()
        {
            self.reject(crate::error::Error::config(
                SocketOptions::BUSY_POLL_RANGE_ERR,
            ));
        }
        self.update_socket(|s| s.tcp_busy_poll = dur)
    }

    /// Sets the TCP keepalive idle time on new sockets; the default turns keepalive on.
    pub fn tcp_keepalive(self, d: impl Into<Option<Duration>>) -> Self {
        self.update_socket(|s| s.tcp_keepalive = d.into())
    }

    /// Sets the TCP keepalive probe interval on new sockets.
    pub fn tcp_keepalive_interval(self, d: impl Into<Option<Duration>>) -> Self {
        self.update_socket(|s| s.tcp_keepalive_interval = d.into())
    }

    /// Sets the TCP keepalive probe count on new sockets.
    pub fn tcp_keepalive_retries(self, n: impl Into<Option<u32>>) -> Self {
        self.update_socket(|s| s.tcp_keepalive_retries = n.into())
    }

    /// Sets `TCP_USER_TIMEOUT` on new sockets; the default leaves the OS setting.
    pub fn tcp_user_timeout(self, d: impl Into<Option<Duration>>) -> Self {
        self.update_socket(|s| s.tcp_user_timeout = d.into())
    }

    /// Sets the socket send buffer size; the default leaves the OS setting.
    pub fn send_buffer_size(self, n: impl Into<Option<usize>>) -> Self {
        self.update_socket(|s| s.send_buffer_size = n.into())
    }

    /// Sets the socket receive buffer size; the default leaves the OS setting.
    pub fn recv_buffer_size(self, n: impl Into<Option<usize>>) -> Self {
        self.update_socket(|s| s.recv_buffer_size = n.into())
    }

    /// Makes an unsupported socket option fail the connection, which is off by default.
    pub fn strict_socket_options(self, on: bool) -> Self {
        self.update_socket(|s| s.strict = on)
    }

    /// Enables Happy Eyeballs with the given delay between connection attempts.
    pub fn happy_eyeballs_delay(self, d: Duration) -> Self {
        self.update_happy_eyeballs(|he| he.resolve_delay = d)
    }

    /// Enables Happy Eyeballs with the given limit on connection attempts.
    pub fn happy_eyeballs_attempts(self, n: usize) -> Self {
        self.update_happy_eyeballs(|he| he.attempt_limit = n)
    }

    /// Tunes address outlier ejection: moves an IP to the back of the dial order after `failures` consecutive connect failures, starting at `base` and capping at `max`.
    pub fn outlier_ejection(mut self, failures: u32, base: Duration, max: Duration) -> Self {
        if failures == 0 || base.is_zero() || max < base {
            self.reject(crate::error::Error::config(
                "outlier_ejection requires failures >= 1, base > 0, and max >= base",
            ));
            return self;
        }
        self.update_socket(|s| {
            s.outliers = Some(crate::net::OutlierConfig {
                failures,
                base,
                max,
            });
        })
    }
}

#[cfg(test)]
#[path = "socket_tests.rs"]
mod tests;
