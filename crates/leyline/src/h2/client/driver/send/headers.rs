use tokio::io::{AsyncRead, AsyncWrite};

use crate::h2::H2Error;
use crate::h2::frame::PRIORITY_LEN;
use crate::h2::hpack::ENTRY_OVERHEAD as HPACK_ENTRY_OVERHEAD;
use crate::wire::DEFAULT_MAX_HEADER_LIST_BYTES;
use crate::wire::RequestHeaders;

use super::*;

impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Driver<T> {
    pub(in crate::h2::client::driver) fn header_list_limit(&self) -> usize {
        self.peer_settings
            .max_header_list_size
            .map_or(DEFAULT_MAX_HEADER_LIST_BYTES, |peer| {
                usize::try_from(peer).map_or(DEFAULT_MAX_HEADER_LIST_BYTES, |peer| {
                    peer.min(DEFAULT_MAX_HEADER_LIST_BYTES)
                })
            })
    }

    pub(in crate::h2::client::driver) fn check_header_list(
        &self,
        pseudo: &[(&str, &str)],
        headers: &RequestHeaders,
        extra: &crate::core::headers::HeaderList,
    ) -> Result<usize, H2Error> {
        let pseudo_size: usize = pseudo
            .iter()
            .map(|(name, value)| name.len() + value.len() + HPACK_ENTRY_OVERHEAD)
            .sum();
        let extra_size: usize = extra
            .iter()
            .map(|(name, value)| name.as_str().len() + value.len() + HPACK_ENTRY_OVERHEAD)
            .sum();
        let size = pseudo_size + headers.h2_list_size() + extra_size;
        let limit = self.header_list_limit();
        if size > limit {
            return Err(H2Error::InvalidRequest(format!(
                "request header list of {size} bytes exceeds the peer's header list limit ({limit})"
            )));
        }
        Ok(size)
    }

    pub(in crate::h2::client::driver) fn write_encoded_headers(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        fragment: &[u8],
    ) {
        let max_frame = self.peer_settings.max_frame_size as usize;
        let priority = self.config.default_priority;
        let prio_overhead = if priority.is_some() { PRIORITY_LEN } else { 0 };
        if fragment.len() + prio_overhead <= max_frame {
            HeadersFrame {
                stream_id,
                end_stream,
                end_headers: true,
                priority,
                fragment,
            }
            .encode(self.writer.out());
        } else {
            let first_cap = max_frame.saturating_sub(prio_overhead).max(1);
            let first_len = first_cap.min(fragment.len());
            HeadersFrame {
                stream_id,
                end_stream,
                end_headers: false,
                priority,
                fragment: &fragment[..first_len],
            }
            .encode(self.writer.out());
            self.write_continuations(stream_id, fragment, first_len, max_frame);
        }
    }

    fn write_continuations(
        &mut self,
        stream_id: u32,
        fragment: &[u8],
        mut offset: usize,
        max_frame: usize,
    ) {
        while offset < fragment.len() {
            let end = (offset + max_frame).min(fragment.len());
            ContinuationFrame {
                stream_id,
                end_headers: end == fragment.len(),
                fragment: &fragment[offset..end],
            }
            .encode(self.writer.out());
            offset = end;
        }
    }
}
