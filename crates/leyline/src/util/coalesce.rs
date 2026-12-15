use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use foldhash::HashMap;
use tokio::sync::watch;

use super::lock;

/// Runs at most one task per key and shares its result with every caller that asks while it runs.
pub(crate) struct Coalesce<K, V>(Arc<Mutex<HashMap<K, watch::Receiver<Option<V>>>>>);

impl<K, V> Clone for Coalesce<K, V> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<K, V> Default for Coalesce<K, V> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<K, V> Coalesce<K, V>
where
    K: Hash + Eq + Clone + Send + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// Joins the task running for `key`, or spawns `open` and forgets it once it finishes.
    pub(crate) fn join_or_spawn<F>(
        &self,
        key: &K,
        open: impl FnOnce() -> F,
        panicked: impl FnOnce() -> V + Send + 'static,
    ) -> impl Future<Output = V> + Send + 'static
    where
        F: Future<Output = V> + Send + 'static,
    {
        let mut guard = RemoveOnDrop {
            registry: Arc::clone(&self.0),
            key: Some(key.clone()),
        };
        let mut rx = {
            let mut map = lock(&self.0);
            if let Some(existing) = map.get(key) {
                guard.key = None;
                existing.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                let open = open();
                tokio::spawn(async move {
                    let _guard = guard;
                    let value = open.await;
                    tx.send_replace(Some(value));
                    drop(_guard);
                });
                map.insert(key.clone(), rx.clone());
                rx
            }
        };
        async move {
            match rx.wait_for(Option::is_some).await {
                Ok(guard) => guard.clone().unwrap_or_else(panicked),
                Err(_) => panicked(),
            }
        }
    }
}

struct RemoveOnDrop<K: Hash + Eq, V> {
    registry: Arc<Mutex<HashMap<K, watch::Receiver<Option<V>>>>>,
    key: Option<K>,
}

impl<K: Hash + Eq, V> Drop for RemoveOnDrop<K, V> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            lock(&self.registry).remove(&key);
        }
    }
}
