use crate::wire::{Scheme, TlsInfo};
use foldhash::HashMap;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::h2::client::H2Client;
#[cfg(feature = "http3")]
use crate::quic::H3Client;

use crate::pool::h1::H1Io;
use crate::profile::Carrier;

pub(crate) struct Opened<C> {
    pub(crate) conn: C,
    pub(crate) tls: TlsInfo,
    pub(crate) started: Instant,
    pub(crate) connect_ms: Option<u32>,
    pub(crate) lane: u8,
    pub(crate) slot: Option<crate::h2::client::Slot>,
    pub(crate) probe: Option<Box<super::liveness::Probe>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegKind {
    Pooled,
    Fresh,
}

impl<C> Opened<C> {
    pub(crate) fn pooled((conn, tls): (C, TlsInfo)) -> Self {
        Self {
            conn,
            tls,
            started: Instant::now(),
            connect_ms: None,
            lane: 0,
            slot: None,
            probe: None,
        }
    }

    pub(crate) fn fresh((conn, tls): (C, TlsInfo), started: Instant) -> Self {
        Self {
            conn,
            tls,
            started,
            connect_ms: Some(crate::wire::ResponseTiming::millis(started)),
            lane: 0,
            slot: None,
            probe: None,
        }
    }

    pub(crate) fn on_lane(mut self, lane: u8) -> Self {
        self.lane = lane;
        self
    }

    pub(crate) fn with_probe(mut self, probe: Option<super::liveness::Probe>) -> Self {
        self.probe = probe.map(Box::new);
        self
    }

    pub(crate) fn with_slot(mut self, slot: Option<crate::h2::client::Slot>) -> Self {
        self.slot = slot;
        self
    }

    pub(crate) fn leg(&self) -> LegKind {
        match self.connect_ms {
            Some(_) => LegKind::Fresh,
            None => LegKind::Pooled,
        }
    }
}

pub(crate) const H1_ONLY_LANE: u8 = u8::MAX;

const INLINE_HOST_MAX: usize = 22;

#[derive(Clone)]
enum HostRepr {
    Inline { len: u8, buf: [u8; INLINE_HOST_MAX] },
    Heap(std::sync::Arc<str>),
}

#[derive(Clone)]
pub(crate) struct HostName(HostRepr);

impl HostName {
    pub(crate) fn new(host: &str) -> Self {
        let bytes = host.as_bytes();
        if bytes.len() <= INLINE_HOST_MAX {
            let mut buf = [0u8; INLINE_HOST_MAX];
            buf[..bytes.len()].copy_from_slice(bytes);
            Self(HostRepr::Inline {
                len: bytes.len() as u8,
                buf,
            })
        } else {
            Self(HostRepr::Heap(std::sync::Arc::from(host)))
        }
    }

    #[inline]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            HostRepr::Inline { len, buf } => &buf[..usize::from(*len)],
            HostRepr::Heap(s) => s.as_bytes(),
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        match &self.0 {
            HostRepr::Inline { len, buf } => {
                std::str::from_utf8(&buf[..usize::from(*len)]).expect("HostName holds valid UTF-8")
            }
            HostRepr::Heap(s) => s,
        }
    }
}

impl std::ops::Deref for HostName {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for HostName {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for HostName {}

impl std::hash::Hash for HostName {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_bytes().hash(state);
    }
}

impl std::fmt::Debug for HostName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl std::fmt::Display for HostName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

const _: () = assert!(
    size_of::<HostName>() == size_of::<String>(),
    "HostName stays the same size as String while avoiding heap allocation for short hosts"
);

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub(crate) struct PoolKey {
    pub(crate) host: HostName,
    pub(crate) port: u16,
    pub(crate) scheme: Scheme,
    pub(crate) proxy: Option<crate::net::ProxyUrl>,
    pub(crate) transport: Carrier,
    pub(crate) partition: Option<u64>,
    pub(crate) lane: u8,
}

impl PoolKey {
    pub(crate) fn host_key(&self) -> Cow<'_, PoolKey> {
        if self.partition.is_none() && self.lane == 0 {
            Cow::Borrowed(self)
        } else {
            Cow::Owned(PoolKey {
                partition: None,
                lane: 0,
                ..self.clone()
            })
        }
    }

    pub(crate) fn h1_key(self) -> PoolKey {
        PoolKey { lane: 0, ..self }
    }
}

pub(crate) struct CachedH1Resp {
    pub(crate) fields: std::sync::Arc<crate::wire::SharedFields>,
    pub(crate) is_head: bool,
    pub(crate) status: u16,
    pub(crate) minor: u8,
    pub(crate) framing: crate::wire::h1::BodyFraming,
}

pub(crate) struct H1SlotInner {
    pub(crate) io: Box<dyn H1Io>,
    pub(crate) buf: bytes::BytesMut,
    pub(crate) opened_at: Instant,
    pub(crate) last_resp: Option<CachedH1Resp>,
    pub(crate) last_resp_hash: u64,
}

pub struct H1Slot {
    pub(crate) inner: Box<H1SlotInner>,
}

const _: () = assert!(
    size_of::<H1Slot>() == size_of::<usize>(),
    "H1Slot stays one pointer so FastH1 and AttemptInner remain compact"
);

impl H1Slot {
    pub(crate) fn new(io: Box<dyn H1Io>) -> Self {
        Self::from_parts(io, bytes::BytesMut::new(), Instant::now())
    }

    pub(crate) fn from_parts(io: Box<dyn H1Io>, buf: bytes::BytesMut, opened_at: Instant) -> Self {
        Self {
            inner: Box::new(H1SlotInner {
                io,
                buf,
                opened_at,
                last_resp: None,
                last_resp_hash: 0,
            }),
        }
    }

    pub(crate) fn into_parts(self) -> (Box<dyn H1Io>, bytes::BytesMut, Instant) {
        let inner = *self.inner;
        (inner.io, inner.buf, inner.opened_at)
    }

    #[inline]
    pub(crate) fn opened_at(&self) -> Instant {
        self.inner.opened_at
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Proto {
    H1,
    H2,
    H3,
}

impl Proto {
    const COUNT: usize = Self::H3 as usize + 1;
}

impl From<http::Version> for Proto {
    fn from(version: http::Version) -> Self {
        match version {
            http::Version::HTTP_2 => Self::H2,
            http::Version::HTTP_3 => Self::H3,
            _ => Self::H1,
        }
    }
}

#[derive(Clone)]
pub(crate) enum MuxHandle {
    H2(H2Client),
    #[cfg(feature = "http3")]
    H3(H3Client),
}

impl MuxHandle {
    pub(crate) fn is_closed(&self) -> bool {
        match self {
            MuxHandle::H2(handle) => handle.is_closed(),
            #[cfg(feature = "http3")]
            MuxHandle::H3(handle) => handle.is_closed(),
        }
    }

    pub(crate) fn open_streams(&self) -> usize {
        match self {
            MuxHandle::H2(handle) => handle.open_streams(),
            #[cfg(feature = "http3")]
            MuxHandle::H3(handle) => handle.open_streams(),
        }
    }

    pub(crate) fn last_idle(&self) -> std::time::Instant {
        match self {
            MuxHandle::H2(handle) => handle.last_idle(),
            #[cfg(feature = "http3")]
            MuxHandle::H3(handle) => handle.last_idle(),
        }
    }
}

pub(crate) trait MuxClient: Clone {
    const VERSION: http::Version;
    fn into_handle(self) -> MuxHandle;
    fn in_handle(handle: &MuxHandle) -> Option<&Self>;
    fn same(&self, other: &Self) -> bool;
    fn is_closed(&self) -> bool;
}

impl MuxClient for H2Client {
    const VERSION: http::Version = http::Version::HTTP_2;

    fn into_handle(self) -> MuxHandle {
        MuxHandle::H2(self)
    }

    fn in_handle(handle: &MuxHandle) -> Option<&Self> {
        match handle {
            MuxHandle::H2(handle) => Some(handle),
            #[cfg(feature = "http3")]
            MuxHandle::H3(_) => None,
        }
    }

    fn same(&self, other: &Self) -> bool {
        H2Client::same(self, other)
    }

    fn is_closed(&self) -> bool {
        H2Client::is_closed(self)
    }
}

#[cfg(feature = "http3")]
impl MuxClient for H3Client {
    const VERSION: http::Version = http::Version::HTTP_3;

    fn into_handle(self) -> MuxHandle {
        MuxHandle::H3(self)
    }

    fn in_handle(handle: &MuxHandle) -> Option<&Self> {
        match handle {
            MuxHandle::H3(handle) => Some(handle),
            MuxHandle::H2(_) => None,
        }
    }

    fn same(&self, other: &Self) -> bool {
        H3Client::same(self, other)
    }

    fn is_closed(&self) -> bool {
        H3Client::is_closed(self)
    }
}

const H1_IDLE_BUCKETS: usize = 16;

#[repr(align(128))]
#[derive(Default)]
struct H1IdleBucket {
    len: std::sync::atomic::AtomicUsize,
    queue: std::sync::Mutex<VecDeque<(H1Slot, TlsInfo, Instant)>>,
}

#[derive(Default)]
pub(crate) struct H1Idle {
    buckets: [H1IdleBucket; H1_IDLE_BUCKETS],
}

fn h1_idle_home() -> usize {
    crate::util::thread_ticket() & (H1_IDLE_BUCKETS - 1)
}

impl H1IdleBucket {
    fn pop_matching<F>(
        &self,
        queue: &mut VecDeque<(H1Slot, TlsInfo, Instant)>,
        accept: &mut F,
    ) -> Option<(H1Slot, TlsInfo, Instant)>
    where
        F: FnMut(&H1Slot, Instant) -> bool,
    {
        while let Some((slot, tls, returned_at)) = queue.pop_back() {
            if accept(&slot, returned_at) {
                self.len.store(queue.len(), Ordering::Release);
                return Some((slot, tls, returned_at));
            }
        }
        self.len.store(0, Ordering::Release);
        None
    }
}

impl H1Idle {
    pub(crate) fn push(&self, item: (H1Slot, TlsInfo, Instant)) {
        let home = h1_idle_home();
        for offset in 0..H1_IDLE_BUCKETS {
            let idx = (home + offset) & (H1_IDLE_BUCKETS - 1);
            let bucket = &self.buckets[idx];
            if let Ok(mut queue) = bucket.queue.try_lock() {
                queue.push_back(item);
                bucket.len.store(queue.len(), Ordering::Release);
                return;
            }
        }
        let bucket = &self.buckets[home];
        let mut queue = crate::util::lock(&bucket.queue);
        queue.push_back(item);
        bucket.len.store(queue.len(), Ordering::Release);
    }

    pub(crate) fn pop_with<F>(&self, mut accept: F) -> Option<(H1Slot, TlsInfo, Instant)>
    where
        F: FnMut(&H1Slot, Instant) -> bool,
    {
        let home = h1_idle_home();
        let mut contended = false;
        for offset in 0..H1_IDLE_BUCKETS {
            let idx = (home + offset) & (H1_IDLE_BUCKETS - 1);
            let bucket = &self.buckets[idx];
            if bucket.len.load(Ordering::Acquire) == 0 {
                continue;
            }
            match bucket.queue.try_lock() {
                Ok(mut queue) => {
                    if let Some(hit) = bucket.pop_matching(&mut queue, &mut accept) {
                        return Some(hit);
                    }
                }
                Err(std::sync::TryLockError::WouldBlock) => contended = true,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    let mut queue = poisoned.into_inner();
                    if let Some(hit) = bucket.pop_matching(&mut queue, &mut accept) {
                        return Some(hit);
                    }
                }
            }
        }
        if !contended {
            return None;
        }
        for offset in 0..H1_IDLE_BUCKETS {
            let idx = (home + offset) & (H1_IDLE_BUCKETS - 1);
            let bucket = &self.buckets[idx];
            if bucket.len.load(Ordering::Acquire) == 0 {
                continue;
            }
            let mut queue = crate::util::lock(&bucket.queue);
            if let Some(hit) = bucket.pop_matching(&mut queue, &mut accept) {
                return Some(hit);
            }
        }
        None
    }

    pub(crate) fn retain<F>(&self, mut keep: F) -> bool
    where
        F: FnMut(&H1Slot, Instant) -> bool,
    {
        let mut non_empty = false;
        for bucket in &self.buckets {
            let mut queue = crate::util::lock(&bucket.queue);
            queue.retain(|(slot, _, returned_at)| keep(slot, *returned_at));
            let len = queue.len();
            bucket.len.store(len, Ordering::Release);
            non_empty |= len > 0;
        }
        non_empty
    }

    pub(crate) fn len(&self) -> usize {
        self.buckets
            .iter()
            .map(|bucket| bucket.len.load(Ordering::Relaxed))
            .sum()
    }
}

pub(crate) struct Stamp(std::sync::atomic::AtomicU64);

#[repr(align(128))]
pub(crate) struct PaddedStamp(Stamp);

impl std::ops::Deref for PaddedStamp {
    type Target = Stamp;

    #[inline]
    fn deref(&self) -> &Stamp {
        &self.0
    }
}

const STAMP_RESOLUTION_NANOS: u64 = 1_000_000;

static EPOCH: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

impl Stamp {
    pub(crate) fn now() -> Self {
        Self(std::sync::atomic::AtomicU64::new(Self::nanos(
            Instant::now(),
        )))
    }

    pub(crate) fn get(&self) -> Instant {
        *EPOCH + std::time::Duration::from_nanos(self.0.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub(crate) fn touch(&self, now: Instant) -> std::time::Duration {
        let now = Self::nanos(now);
        let before = self.0.load(std::sync::atomic::Ordering::Relaxed);
        let idle = now.saturating_sub(before);
        if idle >= STAMP_RESOLUTION_NANOS {
            self.0.store(now, std::sync::atomic::Ordering::Relaxed);
        }
        std::time::Duration::from_nanos(idle)
    }

    fn nanos(at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(*EPOCH).as_nanos()).unwrap_or(u64::MAX)
    }
}

pub(crate) struct MuxEntry {
    pub(crate) handle: MuxHandle,
    pub(crate) opened: Instant,
    pub(crate) last_use: Stamp,
    pub(crate) tls: TlsInfo,
}

impl MuxEntry {
    pub(crate) fn is_dead(&self) -> bool {
        self.handle.is_closed()
    }
}

pub(crate) struct H1Entry {
    pub(crate) idle: H1Idle,
    pub(crate) last_use: PaddedStamp,
    pub(crate) permits: std::sync::Arc<crate::pool::permits::H1Permits>,
    detached: std::sync::atomic::AtomicBool,
}

pub(crate) struct H1Permit {
    entry: std::sync::Arc<H1Entry>,
}

impl H1Permit {
    pub(crate) fn try_acquire(entry: std::sync::Arc<H1Entry>) -> Option<Self> {
        entry.permits.try_acquire().then_some(Self { entry })
    }

    pub(crate) fn entry(&self) -> &std::sync::Arc<H1Entry> {
        &self.entry
    }
}

impl Drop for H1Permit {
    fn drop(&mut self) {
        self.entry.permits.release();
    }
}

#[expect(dead_code, reason = "RAII guard held until the H1 leg finishes")]
pub(crate) enum H1LegPermit {
    Fast(H1Permit),
    Owned(crate::pool::permits::H1OwnedPermit),
}

impl H1Entry {
    pub(crate) fn new(
        idle: H1Idle,
        last_use: Stamp,
        permits: std::sync::Arc<crate::pool::permits::H1Permits>,
    ) -> Self {
        Self {
            idle,
            last_use: PaddedStamp(last_use),
            permits,
            detached: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn detach(&self) {
        self.detached.store(true, Ordering::Release);
    }

    pub(crate) fn is_detached(&self) -> bool {
        self.detached.load(Ordering::Acquire)
    }
}

#[derive(Default)]
pub(crate) struct Entries {
    pub(crate) h1: HashMap<PoolKey, std::sync::Arc<H1Entry>>,
    pub(crate) mux: HashMap<PoolKey, MuxEntry>,
}

pub(crate) enum Evicted {
    H1 { _entry: std::sync::Arc<H1Entry> },
    Mux { _entry: MuxEntry },
}

enum Victim {
    H1(PoolKey),
    Mux(PoolKey),
}

impl Entries {
    pub(crate) fn len(&self) -> usize {
        self.h1.len() + self.mux.len()
    }

    pub(crate) fn evict_lru(&mut self, count: usize) -> Vec<Evicted> {
        let mut evicted = Vec::new();
        while evicted.len() < count {
            let h1 = self
                .h1
                .iter()
                .map(|(key, entry)| (key, entry.last_use.get()))
                .min_by_key(|(_, last_use)| *last_use);
            let mux = self
                .mux
                .iter()
                .map(|(key, entry)| (key, entry.last_use.get()))
                .min_by_key(|(_, last_use)| *last_use);
            let victim = match (h1, mux) {
                (Some((key, h1_use)), Some((_, mux_use))) if h1_use <= mux_use => {
                    Victim::H1(key.clone())
                }
                (_, Some((key, _))) => Victim::Mux(key.clone()),
                (Some((key, _)), None) => Victim::H1(key.clone()),
                (None, None) => break,
            };
            match victim {
                Victim::H1(key) => evicted.extend(self.h1.remove(&key).map(|entry| {
                    entry.detach();
                    Evicted::H1 { _entry: entry }
                })),
                Victim::Mux(key) => {
                    evicted.extend(self.mux.remove(&key).map(|_entry| Evicted::Mux { _entry }))
                }
            }
        }
        evicted
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConnectionStats {
    pub entries: usize,
    pub max_connections: usize,
    pub hits: [u64; Proto::COUNT],
    pub misses: [u64; Proto::COUNT],
    pub evictions_idle: u64,
    pub evictions_lru: u64,
    pub evictions_dead: u64,
    pub stale_probed: u64,
    pub h2_ping_failures: u64,
    pub installs: u64,
    pub busy: usize,
    pub idle: usize,
}

impl ConnectionStats {
    /// Returns how many checkouts on `version` reused a pooled connection.
    pub fn hits(&self, version: http::Version) -> u64 {
        self.hits[Proto::from(version) as usize]
    }

    /// Returns how many checkouts on `version` opened a connection.
    pub fn misses(&self, version: http::Version) -> u64 {
        self.misses[Proto::from(version) as usize]
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Counter {
    EvictionsIdle,
    EvictionsLru,
    EvictionsDead,
    StaleProbed,
    H2PingFailures,
    Installs,
}

impl Counter {
    const COUNT: usize = Self::Installs as usize + 1;
}

const COUNTER_SHARDS: usize = 32;

#[repr(align(128))]
#[derive(Default)]
struct CounterShard {
    hits: [AtomicU64; Proto::COUNT],
    misses: [AtomicU64; Proto::COUNT],
    events: [AtomicU64; Counter::COUNT],
}

pub(crate) struct PoolCounters {
    shards: Box<[CounterShard]>,
}

impl Default for PoolCounters {
    fn default() -> Self {
        Self {
            shards: (0..COUNTER_SHARDS)
                .map(|_| CounterShard::default())
                .collect(),
        }
    }
}

fn counter_shard_index() -> usize {
    crate::util::thread_ticket() & (COUNTER_SHARDS - 1)
}

impl PoolCounters {
    fn shard(&self) -> &CounterShard {
        &self.shards[counter_shard_index()]
    }

    pub(crate) fn add(&self, counter: Counter, n: u64) {
        self.shard().events[counter as usize].fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn checkout(&self, proto: Proto, hit: bool) {
        let shard = self.shard();
        let counts = if hit { &shard.hits } else { &shard.misses };
        counts[proto as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn sum_event(&self, counter: Counter) -> u64 {
        self.shards
            .iter()
            .map(|shard| shard.events[counter as usize].load(Ordering::Relaxed))
            .sum()
    }

    pub(crate) fn snapshot(&self) -> ConnectionStats {
        let mut hits = [0u64; Proto::COUNT];
        let mut misses = [0u64; Proto::COUNT];
        for shard in &self.shards {
            for proto in 0..Proto::COUNT {
                hits[proto] += shard.hits[proto].load(Ordering::Relaxed);
                misses[proto] += shard.misses[proto].load(Ordering::Relaxed);
            }
        }
        ConnectionStats {
            hits,
            misses,
            evictions_idle: self.sum_event(Counter::EvictionsIdle),
            evictions_lru: self.sum_event(Counter::EvictionsLru),
            evictions_dead: self.sum_event(Counter::EvictionsDead),
            stale_probed: self.sum_event(Counter::StaleProbed),
            h2_ping_failures: self.sum_event(Counter::H2PingFailures),
            installs: self.sum_event(Counter::Installs),
            ..ConnectionStats::default()
        }
    }
}
