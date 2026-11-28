use std::collections::HashMap;
use std::hash::Hash;
use std::time::SystemTime;

pub(crate) const MAX_ENTRIES: usize = 1024;

pub(crate) struct ExpiringSet<K> {
    entries: HashMap<K, SystemTime>,
}

impl<K> Default for ExpiringSet<K> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<K: Eq + Hash + Clone> ExpiringSet<K> {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn insert(&mut self, key: K, expiry: SystemTime, now: SystemTime) {
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_ENTRIES {
            self.make_room(now);
        }
        self.entries.insert(key, expiry);
    }

    pub(crate) fn remove(&mut self, key: &K) {
        self.entries.remove(key);
    }

    pub(crate) fn contains<Q: ?Sized + Hash + Eq>(&mut self, key: &Q, now: SystemTime) -> bool
    where
        K: std::borrow::Borrow<Q>,
    {
        match self.entries.get(key) {
            Some(expiry) if *expiry > now => true,
            Some(_) => {
                self.entries.remove(key);
                false
            }
            None => false,
        }
    }

    pub(crate) fn live(&self, now: SystemTime) -> impl Iterator<Item = (&K, SystemTime)> {
        self.entries
            .iter()
            .filter(move |(_, expiry)| **expiry > now)
            .map(|(key, expiry)| (key, *expiry))
    }

    fn make_room(&mut self, now: SystemTime) {
        self.entries.retain(|_, expiry| *expiry > now);
        if self.entries.len() < MAX_ENTRIES {
            return;
        }
        if let Some(oldest) = self
            .entries
            .iter()
            .min_by_key(|(_, expiry)| **expiry)
            .map(|(key, _)| key.clone())
        {
            self.entries.remove(&oldest);
        }
    }
}
