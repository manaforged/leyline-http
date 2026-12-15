use std::future::Future;
use std::hash::BuildHasher;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use foldhash::fast::FixedState;
use lru::LruCache;

use crate::util::coalesce::Coalesce;
use crate::util::lock;

const DNS_CACHE_TTL: Duration = Duration::from_secs(30);
const DNS_SHARDS: usize = 16;
const DNS_SHARD_CAP: NonZeroUsize = match NonZeroUsize::new(64) {
    Some(n) => n,
    None => NonZeroUsize::MIN,
};

type DnsEntry = (Arc<[SocketAddr]>, Instant);
type DnsShardMap = Mutex<LruCache<(String, u16), DnsEntry>>;

#[repr(align(128))]
struct DnsShard(DnsShardMap);

struct DnsCache {
    shards: [DnsShard; DNS_SHARDS],
}

impl DnsCache {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| {
                let mut map = LruCache::unbounded();
                map.resize(DNS_SHARD_CAP);
                DnsShard(Mutex::new(map))
            }),
        }
    }

    fn shard(&self, host: &str, port: u16) -> &DnsShardMap {
        let idx = FixedState::with_seed(0).hash_one((host, port)) as usize & (DNS_SHARDS - 1);
        &self.shards[idx].0
    }

    fn get(&self, host: &str, port: u16) -> Option<Vec<SocketAddr>> {
        let now = Instant::now();
        let mut guard = lock(self.shard(host, port));
        let key = (host.to_owned(), port);
        if let Some((addrs, expires)) = guard.get(&key) {
            if now < *expires {
                return Some(addrs.to_vec());
            }
            guard.pop(&key);
        }
        None
    }

    fn insert(&self, host: String, port: u16, addrs: &[SocketAddr]) {
        if addrs.is_empty() {
            return;
        }
        let expires = Instant::now() + DNS_CACHE_TTL;
        let shard = self.shard(&host, port);
        lock(shard).put((host, port), (Arc::from(addrs), expires));
    }
}

fn system_dns_cache() -> &'static DnsCache {
    static CACHE: OnceLock<DnsCache> = OnceLock::new();
    CACHE.get_or_init(DnsCache::new)
}

pub(crate) type ResolveFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, io::Error>> + Send + 'a>>;

pub(crate) type EchFuture<'a> = Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send + 'a>>;

/// Resolves a host name and port to socket addresses for new connections.
pub trait Resolver: Send + Sync + 'static {
    /// Returns the socket addresses for `host` and `port`.
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, io::Error>> + Send + 'a>>;

    /// Returns an RFC 9460 `ECHConfigList` for `host` and `port` when the resolver can supply HTTPS/SVCB records.
    fn resolve_ech<'a>(
        &'a self,
        _host: &'a str,
        _port: u16,
    ) -> Pin<Box<dyn Future<Output = Option<Vec<u8>>> + Send + 'a>> {
        Box::pin(async { None })
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> ResolveFuture<'a> {
        if let Some(ip) = crate::util::parse_ip_host(host) {
            let addr = SocketAddr::new(ip, port);
            return Box::pin(async move { Ok(vec![addr]) });
        }
        if let Some(cached) = system_dns_cache().get(host, port) {
            return Box::pin(async move { Ok(cached) });
        }
        let host = host.to_owned();
        Box::pin(async move {
            let addr = format!("{host}:{port}");
            let resolved = tokio::task::spawn_blocking(move || {
                addr.to_socket_addrs().map(|it| it.collect::<Vec<_>>())
            })
            .await
            .map_err(io::Error::other)??;
            system_dns_cache().insert(host, port, &resolved);
            Ok(resolved)
        })
    }
}

type Lookup = Result<Vec<SocketAddr>, Arc<io::Error>>;

/// Shares one lookup between concurrent connections to the same host and port.
pub(crate) struct Coalesced {
    inner: Arc<dyn Resolver>,
    running: Coalesce<(String, u16), Lookup>,
    ech_running: Coalesce<(String, u16), Option<Vec<u8>>>,
}

impl Coalesced {
    pub(crate) fn new(inner: Arc<dyn Resolver>) -> Self {
        Self {
            inner,
            running: Coalesce::default(),
            ech_running: Coalesce::default(),
        }
    }
}

impl Resolver for Coalesced {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> ResolveFuture<'a> {
        let inner = Arc::clone(&self.inner);
        let owned = host.to_owned();
        let lookup = self.running.join_or_spawn(
            &(owned.clone(), port),
            move || async move { inner.resolve(&owned, port).await.map_err(Arc::new) },
            || Err(Arc::new(io::Error::other("dns resolve task failed"))),
        );
        Box::pin(async move {
            lookup
                .await
                .map_err(|e| io::Error::new(e.kind(), e.to_string()))
        })
    }

    fn resolve_ech<'a>(&'a self, host: &'a str, port: u16) -> EchFuture<'a> {
        let inner = Arc::clone(&self.inner);
        let owned = host.to_owned();
        let lookup = self.ech_running.join_or_spawn(
            &(owned.clone(), port),
            move || async move { inner.resolve_ech(&owned, port).await },
            || None,
        );
        Box::pin(lookup)
    }
}

#[cfg(test)]
mod tests;
