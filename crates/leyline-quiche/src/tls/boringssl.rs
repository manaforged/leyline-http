use super::*;

use libc::c_long;

#[allow(non_camel_case_types)]
#[repr(transparent)]
struct CRYPTO_BUFFER {
    _unused: c_void,
}

#[repr(C)]
#[allow(non_camel_case_types)]
pub(super) struct SSL_QUIC_METHOD {
    set_read_secret: Option<
        unsafe extern "C" fn(
            ssl: *mut SSL,
            level: crypto::Level,
            cipher: *const SSL_CIPHER,
            secret: *const u8,
            secret_len: usize,
        ) -> c_int,
    >,

    set_write_secret: Option<
        unsafe extern "C" fn(
            ssl: *mut SSL,
            level: crypto::Level,
            cipher: *const SSL_CIPHER,
            secret: *const u8,
            secret_len: usize,
        ) -> c_int,
    >,

    add_handshake_data: Option<
        unsafe extern "C" fn(
            ssl: *mut SSL,
            level: crypto::Level,
            data: *const u8,
            len: usize,
        ) -> c_int,
    >,

    flush_flight: Option<extern "C" fn(ssl: *mut SSL) -> c_int>,

    send_alert: Option<extern "C" fn(ssl: *mut SSL, level: crypto::Level, alert: u8) -> c_int>,
}

#[cfg(test)]
#[repr(C)]
#[allow(non_camel_case_types)]
struct SSL_PRIVATE_KEY_METHOD {
    sign: Option<
        unsafe extern "C" fn(
            ssl: *mut SSL,
            out: *mut u8,
            out_len: *mut usize,
            max_out: usize,
            signature_algorithm: u16,
            r#in: *const u8,
            in_len: usize,
        ) -> ssl_private_key_result_t,
    >,

    decrypt: Option<
        unsafe extern "C" fn(
            ssl: *mut SSL,
            out: *mut u8,
            out_len: *mut usize,
            max_out: usize,
            r#in: *const u8,
            in_len: usize,
        ) -> ssl_private_key_result_t,
    >,

    complete: Option<
        unsafe extern "C" fn(
            ssl: *mut SSL,
            out: *mut u8,
            out_len: *mut usize,
            max_out: usize,
        ) -> ssl_private_key_result_t,
    >,
}

pub(super) static QUICHE_STREAM_METHOD: SSL_QUIC_METHOD = SSL_QUIC_METHOD {
    set_read_secret: Some(set_read_secret),
    set_write_secret: Some(set_write_secret),
    add_handshake_data: Some(add_handshake_data),
    flush_flight: Some(flush_flight),
    send_alert: Some(send_alert),
};

impl Context {
    pub fn set_early_data_enabled(&mut self, _enabled: bool) {
        // SAFETY: the SSL_CTX owned by Context is live and exclusively borrowed.
        unsafe {
            SSL_CTX_set_early_data_enabled(self.as_mut_ptr(), i32::from(_enabled));
        }
    }
}

impl Handshake {
    pub fn set_quic_early_data_context(&mut self, context: &[u8]) -> Result<()> {
        // SAFETY: self.ptr is a live SSL for &mut self; ptr/len come from
        // `context`, which BoringSSL copies before returning.
        map_result(unsafe {
            SSL_set_quic_early_data_context(self.as_mut_ptr(), context.as_ptr(), context.len())
        })
    }

    pub fn set_session(&mut self, session: &[u8]) -> Result<()> {
        // SAFETY: self.ptr is a live SSL; its SSL_CTX is a null-checked borrow;
        // from_bytes returns an owned session that SSL_set_session refs, so we free ours.
        unsafe {
            let ctx = SSL_get_SSL_CTX(self.as_ptr());

            if ctx.is_null() {
                return Err(Error::TlsFail);
            }

            let session = SSL_SESSION_from_bytes(session.as_ptr(), session.len(), ctx);

            if session.is_null() {
                return Err(Error::TlsFail);
            }

            let rc = SSL_set_session(self.as_mut_ptr(), session);
            SSL_SESSION_free(session);

            map_result(rc)
        }
    }

    pub fn reset_early_data_reject(&mut self) {
        // SAFETY: self.ptr is a live SSL exclusively borrowed for &mut self.
        unsafe { SSL_reset_early_data_reject(self.as_mut_ptr()) };
    }

    pub fn curve(&self) -> Option<String> {
        // SAFETY: self.ptr is a live SSL; BoringSSL returns a static NUL-terminated
        // name, or null for an unknown id, which is checked before `CStr::from_ptr`.
        let curve = unsafe {
            let curve_id = SSL_get_curve_id(self.as_ptr());
            if curve_id == 0 {
                return None;
            }

            let curve_name = SSL_get_curve_name(curve_id);
            if curve_name.is_null() {
                return None;
            }
            match ffi::CStr::from_ptr(curve_name).to_str() {
                Ok(v) => v,

                Err(_) => return None,
            }
        };

        Some(curve.to_string())
    }

    pub fn sigalg(&self) -> Option<String> {
        // SAFETY: self.ptr is a live SSL; BoringSSL returns a static NUL-terminated
        // name, or null for an unknown id, which is checked before `CStr::from_ptr`.
        let sigalg = unsafe {
            let sigalg_id = SSL_get_peer_signature_algorithm(self.as_ptr());
            if sigalg_id == 0 {
                return None;
            }

            let sigalg_name = SSL_get_signature_algorithm_name(sigalg_id, 1);
            if sigalg_name.is_null() {
                return None;
            }
            match ffi::CStr::from_ptr(sigalg_name).to_str() {
                Ok(v) => v,

                Err(_) => return None,
            }
        };

        Some(sigalg.to_string())
    }

    pub fn peer_cert_chain(&self) -> Option<Vec<&[u8]>> {
        // SAFETY: get0 borrows the peer's CRYPTO_BUFFER stack from the live SSL;
        // i < sk_num and each slice of CRYPTO_BUFFER_len bytes borrows &self.
        let cert_chain = unsafe {
            let chain = map_result_ptr(SSL_get0_peer_certificates(self.as_ptr())).ok()?;

            let num = sk_num(chain);
            if num == 0 {
                return None;
            }

            let mut cert_chain = vec![];
            for i in 0..num {
                let buffer = map_result_ptr(sk_value(chain, i) as *const CRYPTO_BUFFER).ok()?;

                let out_len = CRYPTO_BUFFER_len(buffer);
                if out_len == 0 {
                    return None;
                }

                let out = CRYPTO_BUFFER_data(buffer);
                let slice = slice::from_raw_parts(out, out_len);

                cert_chain.push(slice);
            }

            cert_chain
        };

        Some(cert_chain)
    }

    pub fn peer_cert(&self) -> Option<&[u8]> {
        // SAFETY: get0 borrows the peer's CRYPTO_BUFFER stack from the live SSL;
        // index 0 is checked against sk_num and the slice borrows &self.
        let peer_cert = unsafe {
            let chain = map_result_ptr(SSL_get0_peer_certificates(self.as_ptr())).ok()?;
            if sk_num(chain) == 0 {
                return None;
            }

            let buffer = map_result_ptr(sk_value(chain, 0) as *const CRYPTO_BUFFER).ok()?;

            let out_len = CRYPTO_BUFFER_len(buffer);
            if out_len == 0 {
                return None;
            }

            let out = CRYPTO_BUFFER_data(buffer);
            slice::from_raw_parts(out, out_len)
        };

        Some(peer_cert)
    }

    // Only used for testing handling of failure during key signing.
    #[cfg(test)]
    pub fn set_failing_private_key_method(&mut self) {
        extern "C" fn failing_sign(
            _ssl: *mut SSL,
            _out: *mut u8,
            _out_len: *mut usize,
            _max_out: usize,
            _signature_algorithm: u16,
            _in: *const u8,
            _in_len: usize,
        ) -> ssl_private_key_result_t {
            ssl_private_key_result_t::ssl_private_key_failure
        }

        extern "C" fn failing_decrypt(
            _ssl: *mut SSL,
            _out: *mut u8,
            _out_len: *mut usize,
            _max_out: usize,
            _in: *const u8,
            _in_len: usize,
        ) -> ssl_private_key_result_t {
            ssl_private_key_result_t::ssl_private_key_failure
        }

        extern "C" fn failing_complete(
            _ssl: *mut SSL,
            _out: *mut u8,
            _out_len: *mut usize,
            _max_out: usize,
        ) -> ssl_private_key_result_t {
            ssl_private_key_result_t::ssl_private_key_failure
        }

        static QUICHE_PRIVATE_KEY_METHOD: SSL_PRIVATE_KEY_METHOD = SSL_PRIVATE_KEY_METHOD {
            decrypt: Some(failing_decrypt),
            sign: Some(failing_sign),
            complete: Some(failing_complete),
        };

        // SAFETY: self.ptr is a live SSL; QUICHE_PRIVATE_KEY_METHOD is a static,
        // so it outlives the SSL as SSL_set_private_key_method requires.
        unsafe {
            SSL_set_private_key_method(self.as_mut_ptr(), &QUICHE_PRIVATE_KEY_METHOD);
        }
    }

    pub fn is_in_early_data(&self) -> bool {
        // SAFETY: self.ptr is a live SSL for &self; SSL_in_early_data only reads it.
        unsafe { SSL_in_early_data(self.as_ptr()) == 1 }
    }

    pub fn early_data_reason(&self) -> u32 {
        // SAFETY: self.ptr is a live SSL for &self; the reason is returned by
        // value as a #[repr(transparent)] c_uint.
        let reuse_reason_status = unsafe { SSL_get_early_data_reason(self.as_ptr()) };
        reuse_reason_status.0
    }
}

pub(super) fn get_session_bytes(session: *mut SSL_SESSION) -> Result<Vec<u8>> {
    // SAFETY: `session` is the live session BoringSSL passed to new_session; on
    // success we own `out_len` bytes at `out`, copy them, then OPENSSL_free them.
    let session_bytes = unsafe {
        let mut out: *mut u8 = ptr::null_mut();
        let mut out_len: usize = 0;

        if SSL_SESSION_to_bytes(session, &mut out, &mut out_len) == 0 {
            return Err(Error::TlsFail);
        }
        let session_bytes = slice::from_raw_parts(out, out_len).to_vec();
        OPENSSL_free(out as *mut c_void);
        session_bytes
    };

    Ok(session_bytes)
}
pub(super) const TLS_ERROR: c_int = 3;

#[allow(non_camel_case_types)]
#[repr(transparent)]
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub struct ssl_early_data_reason_t(pub ::std::os::raw::c_uint);
unsafe extern "C" {
    // SSL_METHOD specific for boringssl.
    #[link_name = "LEYLINE_SSL_CTX_set_tlsext_ticket_keys"]
    pub(super) fn SSL_CTX_set_tlsext_ticket_keys(
        ctx: *mut SSL_CTX,
        key: *const u8,
        key_len: usize,
    ) -> c_int;
    #[link_name = "LEYLINE_SSL_CTX_set_early_data_enabled"]
    fn SSL_CTX_set_early_data_enabled(ctx: *mut SSL_CTX, enabled: i32);

    // BoringSSL exports `SSL_CTX_set1_groups_list` as a real symbol; on
    // OpenSSL it is a header macro. See `openssl_quictls.rs` for the
    // OpenSSL shim.
    #[link_name = "LEYLINE_SSL_CTX_set1_groups_list"]
    pub(super) fn SSL_CTX_set1_groups_list(ctx: *mut SSL_CTX, groups: *const c_char) -> c_int;

    #[link_name = "LEYLINE_SSL_CTX_set_session_cache_mode"]
    pub(super) fn SSL_CTX_set_session_cache_mode(ctx: *mut SSL_CTX, mode: c_int) -> c_int;
    #[link_name = "LEYLINE_SSL_get_ex_new_index"]
    pub(super) fn SSL_get_ex_new_index(
        argl: c_long,
        argp: *const c_void,
        unused: *const c_void,
        dup_unused: *const c_void,
        free_func: *const c_void,
    ) -> c_int;

    #[link_name = "LEYLINE_SSL_get_curve_id"]
    fn SSL_get_curve_id(ssl: *const SSL) -> u16;
    #[link_name = "LEYLINE_SSL_get_curve_name"]
    fn SSL_get_curve_name(curve: u16) -> *const c_char;

    #[link_name = "LEYLINE_SSL_get_peer_signature_algorithm"]
    fn SSL_get_peer_signature_algorithm(ssl: *const SSL) -> u16;
    #[link_name = "LEYLINE_SSL_get_signature_algorithm_name"]
    fn SSL_get_signature_algorithm_name(sigalg: u16, include_curve: i32) -> *const c_char;

    #[link_name = "LEYLINE_SSL_get0_peer_certificates"]
    fn SSL_get0_peer_certificates(ssl: *const SSL) -> *const STACK_OF;

    #[link_name = "LEYLINE_SSL_set_min_proto_version"]
    pub(super) fn SSL_set_min_proto_version(ssl: *mut SSL, version: u16) -> c_int;

    #[link_name = "LEYLINE_SSL_set_max_proto_version"]
    pub(super) fn SSL_set_max_proto_version(ssl: *mut SSL, version: u16) -> c_int;

    #[link_name = "LEYLINE_SSL_set_tlsext_host_name"]
    pub(super) fn SSL_set_tlsext_host_name(ssl: *mut SSL, name: *const c_char) -> c_int;

    #[link_name = "LEYLINE_SSL_set_quic_early_data_context"]
    fn SSL_set_quic_early_data_context(
        ssl: *mut SSL,
        context: *const u8,
        context_len: usize,
    ) -> c_int;

    #[cfg(test)]
    #[link_name = "LEYLINE_SSL_set_private_key_method"]
    fn SSL_set_private_key_method(ssl: *mut SSL, key_method: *const SSL_PRIVATE_KEY_METHOD);

    #[link_name = "LEYLINE_SSL_reset_early_data_reject"]
    fn SSL_reset_early_data_reject(ssl: *mut SSL);

    #[link_name = "LEYLINE_SSL_in_early_data"]
    fn SSL_in_early_data(ssl: *const SSL) -> c_int;

    #[link_name = "LEYLINE_SSL_get_early_data_reason"]
    fn SSL_get_early_data_reason(ssl: *const SSL) -> ssl_early_data_reason_t;

    #[link_name = "LEYLINE_SSL_SESSION_to_bytes"]
    fn SSL_SESSION_to_bytes(
        session: *const SSL_SESSION,
        out: *mut *mut u8,
        out_len: *mut usize,
    ) -> c_int;

    #[link_name = "LEYLINE_SSL_SESSION_from_bytes"]
    fn SSL_SESSION_from_bytes(
        input: *const u8,
        input_len: usize,
        ctx: *const SSL_CTX,
    ) -> *mut SSL_SESSION;

    // STACK_OF

    #[link_name = "LEYLINE_sk_num"]
    fn sk_num(stack: *const STACK_OF) -> usize;

    #[link_name = "LEYLINE_sk_value"]
    fn sk_value(stack: *const STACK_OF, idx: usize) -> *mut c_void;

    // CRYPTO_BUFFER

    #[link_name = "LEYLINE_CRYPTO_BUFFER_len"]
    fn CRYPTO_BUFFER_len(buffer: *const CRYPTO_BUFFER) -> usize;

    #[link_name = "LEYLINE_CRYPTO_BUFFER_data"]
    fn CRYPTO_BUFFER_data(buffer: *const CRYPTO_BUFFER) -> *const u8;
}
