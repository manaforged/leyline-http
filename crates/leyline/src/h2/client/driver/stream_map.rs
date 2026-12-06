use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::sync::mpsc::error::TrySendError;

use super::{PendingSend, ResponseSink, StreamActor};
use crate::h2::client::handle::Streams;

pub(super) struct StreamMap {
    inner: HashMap<u32, StreamActor, BuildHasherDefault<StreamIdHasher>>,
    open: Arc<Streams>,
    stalled: usize,
    stalled_ids: VecDeque<u32>,
    parked: VecDeque<u32>,
}

#[derive(Default)]
struct StreamIdHasher(u64);

impl Hasher for StreamIdHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u32(b as u32);
        }
    }

    fn write_u32(&mut self, n: u32) {
        self.0 = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn write_usize(&mut self, n: usize) {
        self.0 = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn finish(&self) -> u64 {
        self.0.rotate_right(33)
    }
}

impl StreamMap {
    pub(super) fn new(open: Arc<Streams>) -> Self {
        Self {
            inner: HashMap::default(),
            open,
            stalled: 0,
            stalled_ids: VecDeque::new(),
            parked: VecDeque::new(),
        }
    }

    fn publish_after_remove(&self, removed: bool) {
        let len = self.inner.len();
        self.open.open.store(len, Ordering::Relaxed);
        if removed && len == 0 {
            self.open.last_idle.touch(std::time::Instant::now());
        }
    }

    pub(super) fn set_capacity(&self, capacity: usize) {
        self.open.capacity.store(capacity, Ordering::Relaxed);
    }

    pub(super) fn has_stalled(&self) -> bool {
        self.stalled > 0
    }

    pub(super) fn add_stalled(&mut self, stream_id: u32, chunks: usize) {
        self.stalled += chunks;
        if !self.stalled_ids.contains(&stream_id) {
            self.stalled_ids.push_back(stream_id);
        }
    }

    pub(super) fn park(&mut self, stream_id: u32, pending: PendingSend) {
        if let Some(actor) = self.inner.get_mut(&stream_id) {
            actor.extras_mut().pending_send = Some(pending);
            if !self.parked.contains(&stream_id) {
                self.parked.push_back(stream_id);
            }
        }
    }

    pub(super) fn unpark(&mut self, stream_id: u32) {
        self.parked.retain(|&id| id != stream_id);
    }

    pub(super) fn parked(&self) -> usize {
        self.parked.len()
    }

    pub(super) fn next_parked(&mut self) -> Option<u32> {
        self.parked.pop_front()
    }

    pub(super) fn flush_stalled(&mut self) -> Vec<(u32, bool)> {
        let mut drained = Vec::new();
        let count = self.stalled_ids.len();
        for _ in 0..count {
            let Some(sid) = self.stalled_ids.pop_front() else {
                break;
            };
            let Some(actor) = self.inner.get_mut(&sid) else {
                continue;
            };
            let Some(ResponseSink::StreamingEx(sink)) = actor.response_tx.as_ref() else {
                continue;
            };
            let mut closed = false;
            if let Some(extras) = actor.extras.as_deref_mut() {
                while let Some(chunk) = extras.stalled.pop_front() {
                    self.stalled -= 1;
                    match sink.body_tx.try_send(Ok(chunk)) {
                        Ok(()) => {}
                        Err(TrySendError::Full(Ok(chunk))) => {
                            extras.stalled.push_front(chunk);
                            self.stalled += 1;
                            break;
                        }
                        Err(_) => {
                            self.stalled -= extras.stalled.len();
                            extras.stalled.clear();
                            closed = true;
                            break;
                        }
                    }
                }
            }
            if actor.has_stalled() {
                self.stalled_ids.push_back(sid);
            } else if !closed {
                drained.push((sid, actor.remote_done));
            }
        }
        drained
    }

    pub(super) fn get(&self, stream_id: u32) -> Option<&StreamActor> {
        self.inner.get(&stream_id)
    }

    pub(super) fn get_mut(&mut self, stream_id: u32) -> Option<&mut StreamActor> {
        self.inner.get_mut(&stream_id)
    }

    pub(super) fn insert(&mut self, stream_id: u32, actor: StreamActor) {
        self.inner.insert(stream_id, actor);
        self.open.open.store(self.inner.len(), Ordering::Relaxed);
    }

    pub(super) fn remove(&mut self, stream_id: u32) -> Option<StreamActor> {
        let actor = self.inner.remove(&stream_id);
        if let Some(actor) = &actor {
            let stalled = actor.stalled_len();
            if stalled > 0 {
                self.stalled = self.stalled.saturating_sub(stalled);
                self.stalled_ids.retain(|&id| id != stream_id);
            }
        }
        if !self.parked.is_empty() {
            self.unpark(stream_id);
        }
        self.publish_after_remove(actor.is_some());
        actor
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (u32, &StreamActor)> {
        self.inner.iter().map(|(&id, actor)| (id, actor))
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &u32> {
        self.inner.keys()
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = (u32, &mut StreamActor)> {
        self.inner.iter_mut().map(|(&id, actor)| (id, actor))
    }

    pub(super) fn drain(&mut self) -> impl Iterator<Item = (u32, StreamActor)> {
        self.open.open.store(0, Ordering::Relaxed);
        self.stalled = 0;
        self.parked.clear();
        self.inner.drain()
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &StreamActor> {
        self.inner.values()
    }

    pub(super) fn len(&self) -> usize {
        self.inner.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}
