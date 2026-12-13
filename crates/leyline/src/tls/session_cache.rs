use std::hash::BuildHasher;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, OnceLock};

use foldhash::fast::FixedState;
use leyline_bssl::ex_data::Index;
use leyline_bssl::ssl::{Ssl, SslConnectorBuilder, SslRef, SslSession, SslSessionCacheMode};
use lru::LruCache;

use crate::tls::error::TlsError;
use crate::tls::trust::TrustIdentity;
use crate::util::lock;

const SHARDS: usize = 16;

const SHARD_CAPACITY: NonZeroUsize = match NonZeroUsize::new(128) {
    Some(n) => n,
    None => NonZeroUsize::MIN,
};

const POLICY_SEPARATOR: &str = "#trust=";

#[repr(align(128))]
struct Shard(Mutex<LruCache<String, Vec<u8>>>);

#[derive(Clone)]
pub(crate) struct SessionCache {
    shards: Arc<[Shard]>,
    policy: TrustIdentity,
}

struct Slot {
    cache: SessionCache,
    key: String,
}

fn shard_for<'a>(shards: &'a [Shard], key: &str) -> &'a Mutex<LruCache<String, Vec<u8>>> {
    let idx = FixedState::with_seed(0).hash_one(key) as usize & (SHARDS - 1);
    &shards[idx].0
}

fn slot_index() -> Result<Index<Ssl, Slot>, TlsError> {
    static SLOT: OnceLock<Index<Ssl, Slot>> = OnceLock::new();
    if let Some(index) = SLOT.get() {
        return Ok(*index);
    }
    let index = Ssl::new_ex_index().map_err(TlsError::from_stack)?;
    Ok(*SLOT.get_or_init(|| index))
}

fn store(ssl: &mut SslRef, session: SslSession, index: Index<Ssl, Slot>) {
    if let Some(slot) = ssl.ex_data(index)
        && let Ok(der) = session.to_der()
    {
        lock(shard_for(&slot.cache.shards, &slot.key)).put(slot.key.clone(), der);
    }
}

fn fresh(der: &[u8], now_secs: u64) -> bool {
    SslSession::from_der(der)
        .is_ok_and(|session| session.time().saturating_add(u64::from(session.timeout())) > now_secs)
}

impl SessionCache {
    pub(crate) fn new(policy: TrustIdentity) -> Self {
        let shards: Vec<Shard> = (0..SHARDS)
            .map(|_| {
                let mut entries = LruCache::unbounded();
                entries.resize(SHARD_CAPACITY);
                Shard(Mutex::new(entries))
            })
            .collect();
        Self {
            shards: Arc::from(shards),
            policy,
        }
    }

    fn bound(&self, key: &str) -> String {
        format!("{key}{POLICY_SEPARATOR}{}", self.policy.as_str())
    }

    pub(crate) fn key(host: &str, port: u16, route: Option<&crate::net::ProxyUrl>) -> String {
        match route {
            None => format!("{host}:{port}|"),
            Some(proxy) => format!("{host}:{port}|{}", proxy.identity()),
        }
    }

    pub(crate) fn register(builder: &mut SslConnectorBuilder) -> Result<(), TlsError> {
        let index = slot_index()?;
        builder
            .set_session_cache_mode(SslSessionCacheMode::CLIENT | SslSessionCacheMode::NO_INTERNAL);
        builder.set_new_session_callback(move |ssl, session| store(ssl, session, index));
        Ok(())
    }

    pub(crate) fn export(&self, now_secs: u64) -> Vec<(String, Vec<u8>)> {
        let mut entries = Vec::new();
        for shard in &*self.shards {
            let cache = lock(&shard.0);
            let mut part: Vec<(String, Vec<u8>)> = cache
                .iter()
                .filter(|(_, der)| fresh(der, now_secs))
                .map(|(key, der)| (key.clone(), der.clone()))
                .collect();
            part.reverse();
            entries.extend(part);
        }
        entries
    }

    pub(crate) fn import(&self, entries: &[(String, Vec<u8>)], now_secs: u64) {
        let suffix = format!("{POLICY_SEPARATOR}{}", self.policy.as_str());
        for (key, der) in entries
            .iter()
            .filter(|(key, der)| key.ends_with(&suffix) && fresh(der, now_secs))
        {
            lock(shard_for(&self.shards, key)).put(key.clone(), der.clone());
        }
    }

    pub(crate) fn attach(&self, ssl: &mut Ssl, key: &str) -> Result<(), TlsError> {
        let index = slot_index()?;
        let key = self.bound(key);
        let der = lock(shard_for(&self.shards, &key)).get(&key).cloned();
        if let Some(der) = der
            && let Ok(session) = SslSession::from_der(&der)
        {
            // SAFETY: `set_session` requires a session from this `Ssl`'s context. A session parsed from DER carries no context or ex_data, BoringSSL checks its version, cipher, and server name before it resumes, and the cache key binds it to this host, port, route, and TLS policy. `ssl` has not started its handshake.
            drop(unsafe { ssl.set_session(&session) });
        }
        ssl.set_ex_data(
            index,
            Slot {
                cache: self.clone(),
                key,
            },
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "session_cache_tests.rs"]
mod tests;
