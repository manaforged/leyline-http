use std::sync::atomic::Ordering;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::h2::error::ErrorCode;

use crate::h2::H2Error;

use super::*;

const WRITE_STALL_TICKS: u32 = 10;
const QUEUED_WRITE_BATCH: u32 = 4;

#[derive(Default)]
pub(super) struct OutputState {
    goaway_sent: bool,
    progressed: bool,
    stall_ticks: u32,
    stalled: bool,
    deferred: u32,
    woken_streams: u32,
}

impl OutputState {
    pub(super) fn stalled(&self) -> bool {
        self.stalled
    }

    pub(super) fn wrote(&mut self, written: Result<(), H2Error>) -> Result<(), H2Error> {
        written?;
        self.progressed = true;
        self.deferred = 0;
        self.woken_streams = 0;
        Ok(())
    }

    pub(super) fn note_completed(&mut self) {
        self.woken_streams = self.woken_streams.saturating_add(1);
    }

    pub(super) fn should_coalesce(&mut self, has_output: bool) -> bool {
        if has_output && self.woken_streams > 1 {
            self.woken_streams = 0;
            true
        } else {
            false
        }
    }

    pub(super) fn clear_coalesce(&mut self) {
        self.woken_streams = 0;
    }

    pub(super) fn defer(&mut self) {
        self.deferred = self.deferred.saturating_add(1);
    }

    pub(super) fn batch_full(&self) -> bool {
        self.deferred >= QUEUED_WRITE_BATCH
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Driver<T> {
    pub(super) fn goaway_drained(&mut self) -> bool {
        if !self.output.goaway_sent {
            self.output.goaway_sent = true;
            GoAwayFrame {
                last_stream_id: 0,
                error_code: ErrorCode::NoError,
                debug_data: Bytes::new(),
            }
            .encode(self.writer.out());
        }
        !self.writer.has_output()
    }

    pub(super) fn check_write_stall(&mut self) -> Result<(), H2Error> {
        let blocked = self.writer.has_output() && !self.output.progressed;
        self.output.progressed = false;
        self.output.stall_ticks = if blocked {
            self.output.stall_ticks.saturating_add(1)
        } else {
            0
        };
        if self.output.stall_ticks < WRITE_STALL_TICKS {
            return Ok(());
        }
        if self.streams.is_empty() {
            return Err(H2Error::Connection {
                code: ErrorCode::NoError,
                reason: "peer stopped reading with no live streams".into(),
            });
        }
        if !self.output.stalled {
            self.output.stalled = true;
            self.closed.store(true, Ordering::Release);
        }
        Ok(())
    }
}
