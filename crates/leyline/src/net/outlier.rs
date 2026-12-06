use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::time::Instant;

const CONSECUTIVE_FAILURES: u32 = 5;
const BASE_EJECTION: Duration = Duration::from_secs(30);
const MAX_EJECTION: Duration = Duration::from_secs(300);
const MAX_TRACKED: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutlierConfig {
    pub(crate) failures: u32,
    pub(crate) base: Duration,
    pub(crate) max: Duration,
}

impl Default for OutlierConfig {
    fn default() -> Self {
        Self {
            failures: CONSECUTIVE_FAILURES,
            base: BASE_EJECTION,
            max: MAX_EJECTION,
        }
    }
}

/// Moves addresses that keep failing to connect to the back of the dial order for a while.
#[derive(Debug, Default)]
pub(crate) struct Outliers {
    config: OutlierConfig,
    tracked: AtomicUsize,
    records: Mutex<HashMap<SocketAddr, Record>>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Record {
    failures: u32,
    ejections: u32,
    until: Option<Instant>,
}

impl Outliers {
    pub(crate) fn with_config(config: OutlierConfig) -> Self {
        Self {
            config,
            tracked: AtomicUsize::new(0),
            records: Mutex::default(),
        }
    }

    pub(crate) fn failed(&self, addr: SocketAddr) {
        let mut records = crate::util::lock(&self.records);
        if records.len() >= MAX_TRACKED && !records.contains_key(&addr) {
            let now = Instant::now();
            records.retain(|_, record| record.until.is_some_and(|until| until > now));
            self.tracked.store(records.len(), Ordering::Release);
            if records.len() >= MAX_TRACKED {
                return;
            }
        }
        let record = records.entry(addr).or_default();
        record.failures += 1;
        if record.failures >= self.config.failures {
            record.failures = 0;
            record.ejections = record.ejections.saturating_add(1);
            let time = self
                .config
                .base
                .saturating_mul(record.ejections)
                .min(self.config.max);
            record.until = Some(crate::util::saturating_after_tokio(Instant::now(), time));
        }
        self.tracked.store(records.len(), Ordering::Release);
    }

    pub(crate) fn succeeded(&self, addr: SocketAddr) {
        if self.tracked.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut records = crate::util::lock(&self.records);
        if records.remove(&addr).is_some() {
            self.tracked.store(records.len(), Ordering::Release);
        }
    }

    pub(crate) fn order(&self, mut addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
        if self.tracked.load(Ordering::Acquire) == 0 {
            return addrs;
        }
        let records = crate::util::lock(&self.records);
        if records.is_empty() {
            return addrs;
        }
        let now = Instant::now();
        let ejected = |addr: &SocketAddr| {
            records
                .get(addr)
                .and_then(|record| record.until)
                .is_some_and(|until| until > now)
        };
        addrs.sort_by_key(ejected);
        addrs
    }
}

#[cfg(test)]
#[path = "outlier_tests.rs"]
mod tests;
