mod blocking;
mod dial;
mod dns;
pub(crate) mod dns_wire;
mod error;
mod happy_eyeballs;
mod outlier;
pub(crate) mod proxy;
mod resolver;
mod socket;
#[cfg(all(target_os = "linux", any(test, kani, feature = "bench-internals")))]
pub mod uring;

pub(crate) use blocking::{BlockingTcp, probing};
pub(crate) use dial::Dialer;
pub(crate) use dns::{DnsConfig, normalize_host};
pub use error::{NetError, ProxyReply};
pub(crate) use happy_eyeballs::HappyEyeballs;
pub(crate) use outlier::OutlierConfig;
pub use proxy::ProxyUrl;
pub use resolver::Resolver;
#[cfg(all(test, feature = "http3"))]
pub(crate) use resolver::SystemResolver;
pub(crate) use resolver::{EchFuture, ResolveFuture};
pub(crate) use socket::SocketOptions;
#[cfg(feature = "http3")]
pub(crate) use socket::{MAX_UDP_BATCH, bind_udp};
#[cfg(target_os = "linux")]
pub(crate) use socket::{QuickAckStream, allowed_cpus, pin_to_cpu, tcp_info};
#[cfg(all(feature = "http3", target_os = "linux"))]
pub(crate) use socket::{try_recv_udp_batch, try_send_udp_batch, try_send_udp_gso};
