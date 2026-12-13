#![allow(
    clippy::missing_safety_doc,
    clippy::redundant_static_lifetimes,
    clippy::too_many_arguments,
    clippy::unreadable_literal,
    clippy::upper_case_acronyms,
    improper_ctypes,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    unused_imports
)]

use std::convert::TryInto;
use std::ffi::c_void;
use std::os::raw::{c_char, c_int, c_uint, c_ulong};

#[allow(
    clippy::useless_transmute,
    clippy::derive_partial_eq_without_eq,
    clippy::ptr_offset_with_cast,
    dead_code
)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

pub use generated::{ssl_compliance_policy_t, ERR_add_error_data, SSL_set1_groups};
pub use generated::{BIO_new, OPENSSL_free, SSL_ERROR_NONE};

pub use generated::*;

pub const TLSEXT_cert_compression_zstd: i32 = 3;

unsafe extern "C" {
    /// Copies a finished TLS 1.3 connection's read and write traffic secrets.
    #[link_name = "LEYLINE_SSL_copy_traffic_secrets"]
    pub fn SSL_copy_traffic_secrets(
        ssl: *const SSL,
        out_read: *mut u8,
        out_write: *mut u8,
        max_len: usize,
        out_len: *mut usize,
    ) -> c_int;
    /// Passes one post-handshake NewSessionTicket message to the SSL.
    #[link_name = "LEYLINE_SSL_process_post_handshake"]
    pub fn SSL_process_post_handshake(ssl: *mut SSL, msg: *const u8, msg_len: usize) -> c_int;
}

#[cfg(target_pointer_width = "64")]
pub type BN_ULONG = u64;
#[cfg(target_pointer_width = "32")]
pub type BN_ULONG = u32;

#[must_use]
pub const fn ERR_PACK(l: c_int, f: c_int, r: c_int) -> c_ulong {
    ((l as c_ulong & 0x0FF) << 24) | ((f as c_ulong & 0xFFF) << 12) | (r as c_ulong & 0xFFF)
}

#[must_use]
pub const fn ERR_GET_LIB(l: c_uint) -> c_int {
    ((l >> 24) & 0x0FF) as c_int
}

#[must_use]
pub const fn ERR_GET_FUNC(l: c_uint) -> c_int {
    ((l >> 12) & 0xFFF) as c_int
}

#[must_use]
pub const fn ERR_GET_REASON(l: c_uint) -> c_int {
    (l & 0xFFF) as c_int
}

pub fn init() {
    // SAFETY: CRYPTO_library_init takes no arguments and is a documented no-op
    // in this BoringSSL, so any number of calls from any thread is fine.
    unsafe {
        CRYPTO_library_init();
    }
}

#[inline]
pub fn cbs_init(data: &[u8]) -> CBS {
    CBS {
        data: data.as_ptr(),
        len: data.len(),
    }
}
