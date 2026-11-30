use std::ffi::CStr;

use crate::ffi::{
    OpenSSL_version, OpenSSL_version_num, OPENSSL_DIR, OPENSSL_PLATFORM, OPENSSL_VERSION,
};

#[must_use]
pub fn number() -> i64 {
    // SAFETY: `OpenSSL_version_num` takes no arguments and returns a constant.
    unsafe { OpenSSL_version_num() as i64 }
}

#[must_use]
pub fn version() -> &'static str {
    // SAFETY: `OpenSSL_version` returns a non-null pointer to a static NUL-terminated string literal (crypto.h), so `'static` holds.
    unsafe {
        CStr::from_ptr(OpenSSL_version(OPENSSL_VERSION))
            .to_str()
            .unwrap()
    }
}

#[must_use]
pub fn platform() -> &'static str {
    // SAFETY: `OpenSSL_version` returns a non-null pointer to a static NUL-terminated string literal (crypto.h), so `'static` holds.
    unsafe {
        CStr::from_ptr(OpenSSL_version(OPENSSL_PLATFORM))
            .to_str()
            .unwrap()
    }
}

#[must_use]
pub fn dir() -> &'static str {
    // SAFETY: `OpenSSL_version` returns a non-null pointer to a static NUL-terminated string literal (crypto.h), so `'static` holds.
    unsafe {
        CStr::from_ptr(OpenSSL_version(OPENSSL_DIR))
            .to_str()
            .unwrap()
    }
}
