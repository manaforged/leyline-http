/// Initial HTTP/2 stream window, matched to leyline's bare profile.
pub const H2_STREAM_WINDOW: u32 = 2 * 1024 * 1024;
/// Initial HTTP/2 connection window, matched to leyline's bare profile.
pub const H2_CONNECTION_WINDOW: u32 = 5 * 1024 * 1024;
/// Largest HTTP/2 frame payload, matched to leyline's bare profile.
pub const H2_MAX_FRAME: u32 = 65_536;
/// The per-request header the gateway echoes back.
pub const REQUEST_ID: &str = "x-request-id";

/// The unique item URL under `base` for request `seq`.
pub fn item_url(base: &str, seq: u64) -> String {
    format!("{base}api/v1/items/{seq}")
}

/// The request id the gateway expects for request `seq`.
pub fn request_id(seq: u64) -> String {
    format!("req-{seq}")
}
