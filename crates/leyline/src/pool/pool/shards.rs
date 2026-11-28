use std::hash::{BuildHasher, Hash};
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use foldhash::HashMap;
use foldhash::fast::RandomState;

use super::slots::H1Slots;
use crate::pool::types::{Entries, PoolKey};

const MIN_ENTRIES_PER_SHARD: usize = 16;
const MAX_SHARDS: usize = 64;

#[repr(align(128))]
#[derive(Default)]
pub(super) struct Shard {
    pub(super) entries: RwLock<Entries>,
    pub(super) h1_permits: RwLock<HashMap<PoolKey, H1Slots>>,
}

pub(super) struct Shards {
    list: Box<[Shard]>,
    hasher: RandomState,
    total: AtomicUsize,
    limit: usize,
    next_evict: AtomicUsize,
}

impl Shards {
    pub(super) fn new(max_connections: usize) -> Self {
        let wanted = (max_connections / MIN_ENTRIES_PER_SHARD).clamp(32, MAX_SHARDS);
        let count = 1 << wanted.ilog2();
        Self {
            list: (0..count).map(|_| Shard::default()).collect(),
            hasher: RandomState::default(),
            total: AtomicUsize::new(0),
            limit: max_connections,
            next_evict: AtomicUsize::new(0),
        }
    }

    pub(super) fn of(&self, key: &impl Hash) -> &Shard {
        let at = self.hasher.hash_one(key) as usize & (self.list.len() - 1);
        &self.list[at]
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Shard> {
        self.list.iter()
    }

    pub(super) fn evict_order<'a>(&'a self, skip: &'a Shard) -> impl Iterator<Item = &'a Shard> {
        let len = self.list.len();
        let start = self.next_evict.fetch_add(1, Ordering::Relaxed) & (len - 1);
        let (tail, head) = self.list.split_at(start);
        let rotated = head.iter().chain(tail.iter());
        rotated
            .filter(move |shard| !std::ptr::eq(*shard, skip))
            .chain(std::iter::once(skip))
    }

    pub(super) fn added(&self) {
        self.total.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn removed(&self, count: usize) {
        self.total.fetch_sub(count, Ordering::Relaxed);
    }

    pub(super) fn over_limit(&self) -> usize {
        self.total
            .load(Ordering::Relaxed)
            .saturating_sub(self.limit)
    }

    pub(super) fn over_limit_with_one_more(&self) -> usize {
        (self.total.load(Ordering::Relaxed) + 1).saturating_sub(self.limit)
    }
}
