use std::ffi::CStr;

use crate::ffi::{
    OpenSSL_version, OpenSSL_version_num, OPENSSL_DIR, OPENSSL_PLATFORM, OPENSSL_VERSION,
};

#[must_use]
pub fn number() -> i64 {
    // SAFETY: `OpenSSL_version_num` takes no arguments and returns a constant.
    unsafe { OpenSSL_version_num() as i64 }
}

fn version_str(which: libc::c_int) -> &'static str {
    // SAFETY: `OpenSSL_version` returns a non-null pointer to a static NUL-terminated string literal (crypto.h), so `'static` holds.
    unsafe {
        CStr::from_ptr(OpenSSL_version(which))
            .to_str()
            .expect("invariant: OpenSSL_version returns ASCII string literals (crypto.cc)")
    }
}

#[must_use]
pub fn version() -> &'static str {
    version_str(OPENSSL_VERSION)
}

#[must_use]
pub fn platform() -> &'static str {
    version_str(OPENSSL_PLATFORM)
}

#[must_use]
pub fn dir() -> &'static str {
    version_str(OPENSSL_DIR)
}
