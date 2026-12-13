use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::Pool;
use crate::error::Error;
use crate::pool::H1Slot;
use crate::pool::permits::{H1OwnedPermit, H1Permits};
use crate::pool::types::{
    Counter, Entries, Evicted, H1Entry, H1Idle, H1Permit, MuxClient, MuxEntry, PoolKey, Proto,
    Stamp,
};
use crate::util::{read, write};
use crate::wire::TlsInfo;

pub(super) fn is_past_lifetime(
    opened: Instant,
    max_lifetime: Option<Duration>,
    now: Instant,
) -> bool {
    max_lifetime.is_some_and(|lifetime| now.saturating_duration_since(opened) >= lifetime)
}

pub(super) fn is_past_idle(since: Instant, idle_timeout: Duration, now: Instant) -> bool {
    now.saturating_duration_since(since) >= idle_timeout
}

pub(super) fn h1_stale_for(
    opened: Instant,
    returned_at: Instant,
    idle_timeout: Duration,
    max_lifetime: Option<Duration>,
    now: Instant,
) -> Option<Counter> {
    if is_past_lifetime(opened, max_lifetime, now) {
        Some(Counter::EvictionsDead)
    } else if is_past_idle(returned_at, idle_timeout, now) {
        Some(Counter::EvictionsIdle)
    } else {
        None
    }
}

pub(super) fn mux_stale_for(
    entry: &MuxEntry,
    idle_timeout: Duration,
    max_lifetime: Option<Duration>,
    now: Instant,
) -> Option<Counter> {
    if entry.is_dead() || is_past_lifetime(entry.opened, max_lifetime, now) {
        Some(Counter::EvictionsDead)
    } else if entry.handle.open_streams() == 0
        && is_past_idle(
            entry.last_use.get().max(entry.handle.last_idle()),
            idle_timeout,
            now,
        )
    {
        Some(Counter::EvictionsIdle)
    } else {
        None
    }
}

impl Pool {
    pub(crate) fn checkout_mux<C: MuxClient>(&self, key: &PoolKey) -> Option<(C, TlsInfo)> {
        self.checkout_mux_idle(key, Instant::now())
            .map(|(conn, tls, _)| (conn, tls))
    }

    fn mux_stale(&self, entry: &MuxEntry, now: Instant) -> Option<Counter> {
        mux_stale_for(
            entry,
            self.config.idle_timeout,
            self.config.max_lifetime,
            now,
        )
    }

    pub(crate) fn checkout_mux_warm(
        &self,
        key: &PoolKey,
        now: Instant,
        ping_after_idle: Option<Duration>,
    ) -> Option<(crate::h2::client::H2Client, TlsInfo)> {
        let shard = self.conns.shards.of(key);
        let entries = read(&shard.entries);
        let entry = entries.mux.get(key)?;
        if self.mux_stale(entry, now).is_some() {
            return None;
        }
        let conn = crate::h2::client::H2Client::in_handle(&entry.handle)?;
        if let Some(after_idle) = ping_after_idle {
            let idle = now.saturating_duration_since(entry.last_use.get());
            if idle >= after_idle || conn.has_unanswered_timeout() {
                return None;
            }
        }
        entry.last_use.touch(now);
        Some((conn.clone(), entry.tls.clone()))
    }

    pub(crate) fn checkout_mux_idle<C: MuxClient>(
        &self,
        key: &PoolKey,
        now: Instant,
    ) -> Option<(C, TlsInfo, Duration)> {
        let mut stale_counter = None;
        let shard = self.conns.shards.of(key);
        let hit = match read(&shard.entries).mux.get(key) {
            Some(entry) => match self.mux_stale(entry, now) {
                Some(counter) => {
                    stale_counter = Some(counter);
                    None
                }
                None => C::in_handle(&entry.handle)
                    .map(|conn| (conn.clone(), entry.tls.clone(), entry.last_use.touch(now))),
            },
            None => None,
        };
        if stale_counter.is_some() {
            let mut entries = write(&shard.entries);
            if let Some(counter) = entries
                .mux
                .get(key)
                .and_then(|entry| self.mux_stale(entry, now))
            {
                entries.mux.remove(key);
                self.conns.shards.removed(1);
                self.conns.bump_gen();
                self.conns.counters.add(counter, 1);
            }
        }
        hit
    }

    pub(crate) fn install_mux<C: MuxClient>(
        &self,
        key: PoolKey,
        handle: C,
        tls: TlsInfo,
    ) -> (C, TlsInfo) {
        let now = Instant::now();
        let shard = self.conns.shards.of(&key);
        let mut entries = write(&shard.entries);
        if let Some(existing) = entries.mux.get(&key)
            && !existing.is_dead()
            && !self.past_lifetime(existing.opened, now)
            && let Some(conn) = C::in_handle(&existing.handle)
        {
            return (conn.clone(), existing.tls.clone());
        }
        if !self.config.keepalive {
            return (handle, tls);
        }
        let removed_h1 = entries.h1.remove(&key);
        if let Some(old) = &removed_h1 {
            old.detach();
            self.conns.bump_gen();
        }
        let replaces = removed_h1.is_some() || entries.mux.contains_key(&key);
        let evicted = if replaces {
            Vec::new()
        } else {
            self.evict_for_new_entry(&mut entries)
        };
        let out = (handle.clone(), tls.clone());
        entries.mux.insert(
            key,
            MuxEntry {
                handle: handle.into_handle(),
                opened: now,
                last_use: Stamp::now(),
                tls,
            },
        );
        drop(entries);
        drop(evicted);
        self.evict_excess_across_shards(shard);
        self.conns.counters.add(Counter::Installs, 1);
        self.watch_idle();
        out
    }

    pub(crate) fn checkout_h1(&self, key: &PoolKey, now: Instant) -> Option<(H1Slot, TlsInfo)> {
        self.checkout_h1_aged(key, now)
            .map(|(slot, tls, _, _)| (slot, tls))
    }

    pub(crate) fn checkout_h1_with_permit(
        &self,
        key: &PoolKey,
        now: Instant,
    ) -> Option<(H1Permit, H1Slot, TlsInfo, Duration)> {
        struct CachedH1 {
            pool_id: u64,
            epoch: u64,
            key: PoolKey,
            entry: std::sync::Weak<H1Entry>,
        }
        thread_local! {
            static LAST_H1: std::cell::RefCell<[Option<CachedH1>; 8]> =
                const { std::cell::RefCell::new([const { None }; 8]) };
        }
        let pool_id = self.pool_id();
        let epoch = self.pool_gen();
        let idx = (pool_id as usize) & 7;
        let entry = if let Some(cached) = LAST_H1.with_borrow(|slots| {
            slots[idx]
                .as_ref()
                .filter(|c| c.pool_id == pool_id && c.epoch == epoch && c.key == *key)
                .and_then(|c| c.entry.upgrade())
                .filter(|e| !e.is_detached())
        }) {
            cached
        } else {
            let entries = read(&self.conns.shards.of(key).entries);
            let entry = Arc::clone(entries.h1.get(key)?);
            drop(entries);
            LAST_H1.with_borrow_mut(|slots| {
                slots[idx] = Some(CachedH1 {
                    pool_id,
                    epoch,
                    key: key.clone(),
                    entry: Arc::downgrade(&entry),
                });
            });
            entry
        };
        let permit = H1Permit::try_acquire(entry)?;
        let hit = permit.entry().idle.pop_with(|slot, returned_at| {
            if let Some(counter) = h1_stale_for(
                slot.opened_at(),
                returned_at,
                self.config.idle_timeout,
                self.config.max_lifetime,
                now,
            ) {
                self.conns.counters.add(counter, 1);
                false
            } else {
                true
            }
        });
        let Some((slot, tls, returned_at)) = hit else {
            drop(permit);
            return None;
        };
        permit.entry().last_use.touch(now);
        Some((
            permit,
            slot,
            tls,
            now.saturating_duration_since(returned_at),
        ))
    }

    pub(crate) fn checkout_h1_aged(
        &self,
        key: &PoolKey,
        now: Instant,
    ) -> Option<(H1Slot, TlsInfo, Duration, Arc<H1Entry>)> {
        let entries = read(&self.conns.shards.of(key).entries);
        let hit = entries.h1.get(key).and_then(|entry| {
            let (slot, tls, returned_at) = entry.idle.pop_with(|slot, returned_at| {
                if let Some(counter) = h1_stale_for(
                    slot.opened_at(),
                    returned_at,
                    self.config.idle_timeout,
                    self.config.max_lifetime,
                    now,
                ) {
                    self.conns.counters.add(counter, 1);
                    false
                } else {
                    true
                }
            })?;
            entry.last_use.touch(now);
            Some((
                slot,
                tls,
                now.saturating_duration_since(returned_at),
                Arc::clone(entry),
            ))
        });
        self.conns.counters.checkout(Proto::H1, hit.is_some());
        hit
    }

    pub(crate) fn return_h1(&self, key: &PoolKey, slot: H1Slot, tls: TlsInfo) -> bool {
        if !self.config.keepalive {
            return false;
        }
        self.park_h1(key, slot, tls)
    }

    pub(crate) fn return_h1_entry(
        &self,
        entry: &H1Entry,
        slot: H1Slot,
        tls: TlsInfo,
        now: Instant,
    ) -> bool {
        if !self.config.keepalive || self.past_lifetime(slot.opened_at(), now) {
            return false;
        }
        entry.idle.push((slot, tls, now));
        if entry.is_detached() {
            entry.idle.retain(|_, _| false);
            return false;
        }
        entry.last_use.touch(now);
        self.watch_idle();
        true
    }

    pub(crate) fn return_h1_direct(
        &self,
        entry: Option<&Arc<H1Entry>>,
        key: &PoolKey,
        slot: H1Slot,
        tls: TlsInfo,
    ) -> bool {
        if !self.config.keepalive {
            return false;
        }
        let now = Instant::now();
        if self.past_lifetime(slot.opened_at(), now) {
            return false;
        }
        if let Some(entry) = entry
            && !entry.is_detached()
        {
            return self.return_h1_entry(entry, slot, tls, now);
        }
        let parked = self.park_h1_locked(key, slot, tls, now);
        self.watch_idle();
        parked
    }

    pub(crate) fn install_h1(&self, key: &PoolKey, slot: H1Slot, tls: TlsInfo) -> bool {
        let parked = self.park_h1(key, slot, tls);
        if parked {
            self.note(Counter::Installs);
        }
        parked
    }

    pub(crate) fn park_h1(&self, key: &PoolKey, slot: H1Slot, tls: TlsInfo) -> bool {
        let now = Instant::now();
        if self.past_lifetime(slot.opened_at(), now) {
            return false;
        }
        let parked = self.park_h1_locked(key, slot, tls, now);
        self.watch_idle();
        parked
    }

    fn park_h1_locked(&self, key: &PoolKey, slot: H1Slot, tls: TlsInfo, now: Instant) -> bool {
        let shard = self.conns.shards.of(key);
        {
            let entries = read(&shard.entries);
            if let Some(entry) = entries.h1.get(key) {
                entry.idle.push((slot, tls, now));
                entry.last_use.touch(now);
                return true;
            }
            if entries.mux.contains_key(key) {
                return false;
            }
        }
        let permits = Arc::clone(&self.h1_slots(key).permits);
        let mut entries = write(&shard.entries);
        if let Some(entry) = entries.h1.get(key) {
            entry.idle.push((slot, tls, now));
            entry.last_use.touch(now);
            return true;
        }
        if entries.mux.contains_key(key) {
            return false;
        }
        let evicted = self.evict_for_new_entry(&mut entries);
        let idle = H1Idle::default();
        idle.push((slot, tls, now));
        entries.h1.insert(
            key.clone(),
            Arc::new(H1Entry::new(idle, Stamp::now(), permits)),
        );
        drop(entries);
        drop(evicted);
        self.evict_excess_across_shards(shard);
        true
    }

    fn evict_excess_across_shards(&self, skip: &super::shards::Shard) {
        let shards = &self.conns.shards;
        if shards.over_limit() == 0 {
            return;
        }
        let mut evicted = Vec::new();
        for shard in shards.evict_order(skip) {
            let excess = shards.over_limit();
            if excess == 0 {
                break;
            }
            let mut entries = write(&shard.entries);
            let removed = entries.evict_lru(excess);
            if !removed.is_empty() {
                shards.removed(removed.len());
                self.conns.bump_gen();
                self.conns
                    .counters
                    .add(Counter::EvictionsLru, removed.len() as u64);
                evicted.extend(removed);
            }
        }
        drop(evicted);
    }

    fn past_lifetime(&self, opened: Instant, now: Instant) -> bool {
        is_past_lifetime(opened, self.config.max_lifetime, now)
    }

    fn evict_for_new_entry(&self, entries: &mut Entries) -> Vec<Evicted> {
        let shards = &self.conns.shards;
        let evicted = entries.evict_lru(shards.over_limit_with_one_more());
        if !evicted.is_empty() {
            shards.removed(evicted.len());
            self.conns.bump_gen();
            self.conns
                .counters
                .add(Counter::EvictionsLru, evicted.len() as u64);
        }
        shards.added();
        evicted
    }

    fn h1_slots(&self, key: &PoolKey) -> H1Slots {
        let max_per_host = self.config.max_h1_conns_per_host;
        let host = key.host_key();
        let shard = self.conns.shards.of(&*host);
        if let Some(slots) = read(&shard.h1_permits).get(&*host).cloned() {
            return slots;
        }
        let mut permits = write(&shard.h1_permits);
        match permits.get(&*host).cloned() {
            Some(slots) => slots,
            None => permits
                .entry(host.clone().into_owned())
                .or_insert_with(|| H1Slots::new(max_per_host))
                .clone(),
        }
    }

    pub(crate) fn try_acquire_h1_permit(&self, key: &PoolKey) -> Option<H1OwnedPermit> {
        let slots = self.h1_slots(key);
        slots.permits.try_acquire_owned()
    }

    pub(crate) fn try_acquire_h1_permit_fast(&self, key: &PoolKey) -> Option<H1OwnedPermit> {
        let host = key.host_key();
        let shard = self.conns.shards.of(&*host);
        let slots = read(&shard.h1_permits);
        slots
            .get(&*host)
            .and_then(|slots| slots.permits.try_acquire_owned())
    }

    #[cold]
    pub(crate) async fn acquire_h1_permit_slow(
        &self,
        key: &PoolKey,
    ) -> Result<H1OwnedPermit, Error> {
        let slots = self.h1_slots(key);
        if let Some(permit) = slots.permits.try_acquire_owned() {
            return Ok(permit);
        }
        let _pending = Pending::enter(&slots.pending, self.config.max_h1_pending_per_host)?;
        Ok(slots.permits.acquire_owned().await)
    }
}

#[derive(Clone)]
pub(super) struct H1Slots {
    pub(super) permits: Arc<H1Permits>,
    pending: Arc<AtomicUsize>,
}

impl H1Slots {
    fn new(max_per_host: usize) -> Self {
        Self {
            permits: Arc::new(H1Permits::new(max_per_host)),
            pending: Arc::default(),
        }
    }
}

struct Pending(Arc<AtomicUsize>);

impl Pending {
    fn enter(count: &Arc<AtomicUsize>, limit: Option<usize>) -> Result<Self, Error> {
        let held = Self(Arc::clone(count));
        let before = count.fetch_add(1, Ordering::Relaxed);
        if limit.is_some_and(|limit| before >= limit) {
            return Err(Error::overloaded());
        }
        Ok(held)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
