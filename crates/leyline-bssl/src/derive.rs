//! Shared secret derivation.
use crate::ffi;
use foreign_types::ForeignTypeRef;
use openssl_macros::corresponds;
use std::marker::PhantomData;
use std::ptr;

use crate::error::ErrorStack;
use crate::pkey::{HasPrivate, PKeyRef};
use crate::{cvt, cvt_p};

/// A type used to derive a shared secret between two keys.
pub struct Deriver<'a>(*mut ffi::EVP_PKEY_CTX, PhantomData<&'a ()>);

// SAFETY: every method that touches the EVP_PKEY_CTX takes `&mut self`, so a shared `&Deriver` exposes no access to it.
unsafe impl Sync for Deriver<'_> {}
// SAFETY: the EVP_PKEY_CTX is exclusively owned and has no thread affinity; the key it references is ref-counted and thread-safe.
unsafe impl Send for Deriver<'_> {}

impl Drop for Deriver<'_> {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the non-null EVP_PKEY_CTX this value owns from `EVP_PKEY_CTX_new`, freed once here.
        unsafe {
            ffi::EVP_PKEY_CTX_free(self.0);
        }
    }
}

#[allow(clippy::len_without_is_empty)]
impl<'a> Deriver<'a> {
    /// Creates a new `Deriver` using the provided private key.
    #[corresponds(EVP_PKEY_derive_init)]
    pub fn new<T>(key: &'a PKeyRef<T>) -> Result<Deriver<'a>, ErrorStack>
    where
        T: HasPrivate,
    {
        // SAFETY: `key` is a live EVP_PKEY that the new context up-refs; a null context is rejected by `cvt_p`, and on init failure the owned `Deriver` frees it.
        unsafe {
            cvt_p(ffi::EVP_PKEY_CTX_new(key.as_ptr(), ptr::null_mut()))
                .map(|p| Deriver(p, PhantomData))
                .and_then(|ctx| cvt(ffi::EVP_PKEY_derive_init(ctx.0)).map(|_| ctx))
        }
    }

    /// Returns the size of the shared secret.
    ///
    /// It can be used to size the buffer passed to [`Deriver::derive`].
    #[corresponds(EVP_PKEY_derive)]
    pub fn len(&mut self) -> Result<usize, ErrorStack> {
        // SAFETY: `self.0` is a live, derive-initialized context; a null output buffer asks only for the length, written to the local `len`.
        unsafe {
            let mut len = 0;
            cvt(ffi::EVP_PKEY_derive(self.0, ptr::null_mut(), &mut len)).map(|_| len)
        }
    }

    /// Derives a shared secret between the two keys, writing it into the buffer.
    ///
    /// Returns the number of bytes written.
    #[corresponds(EVP_PKEY_derive)]
    pub fn derive(&mut self, buf: &mut [u8]) -> Result<usize, ErrorStack> {
        let mut len = buf.len();
        // SAFETY: `self.0` is a live context and `len` equals `buf.len()`, so BoringSSL writes at most that many bytes into `buf`.
        unsafe { cvt(ffi::EVP_PKEY_derive(self.0, buf.as_mut_ptr(), &mut len)).map(|_| len) }
    }
}

#[cfg(test)]
mod test {}
