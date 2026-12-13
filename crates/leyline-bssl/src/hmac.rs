use crate::error::ErrorStack;
use crate::foreign_types::ForeignTypeRef;
use crate::hash::MessageDigest;
use crate::{cvt, cvt_p};
use openssl_macros::corresponds;

foreign_type_and_impl_send_sync! {
    type CType = ffi::HMAC_CTX;
    fn drop = ffi::HMAC_CTX_free;

    pub struct HmacCtx;
}

impl HmacCtxRef {
    /// Configures HmacCtx to use `md` as the hash function and `key` as the key.
    ///
    #[corresponds(HMAC_Init_ex)]
    pub fn init(&mut self, key: &[u8], md: &MessageDigest) -> Result<(), ErrorStack> {
        ffi::init();

        // SAFETY: `self` is a live HMAC_CTX borrowed mutably; `key` is valid for `key.len()` bytes and `md` is a static EVP_MD.
        unsafe {
            cvt(ffi::HMAC_Init_ex(
                self.as_ptr(),
                key.as_ptr().cast(),
                key.len(),
                md.as_ptr(),
                core::ptr::null_mut(),
            ))
        }
    }
}

/// Provides an init-update-finalize API for HMAC.
pub struct Hmac(*mut ffi::HMAC_CTX);

impl Hmac {
    /// Creates a new HMAC object with the given key and hash algorithm.
    pub fn init(key: &[u8], md: &MessageDigest) -> Result<Hmac, ErrorStack> {
        ffi::init();

        // SAFETY: `HMAC_CTX_new` returns an owned context or null, which `cvt_p` rejects.
        let hmac = Hmac(unsafe { cvt_p(ffi::HMAC_CTX_new())? });
        // SAFETY: `hmac.0` is the live context `hmac` owns and frees on drop, also on error; `key` is valid for `key.len()` bytes and `md` is a static EVP_MD.
        unsafe {
            cvt(ffi::HMAC_Init_ex(
                hmac.0,
                key.as_ptr().cast(),
                key.len(),
                md.as_ptr(),
                core::ptr::null_mut(),
            ))?;
        }
        Ok(hmac)
    }

    /// Updates the HMAC input.
    pub fn update(&mut self, data: &[u8]) -> Result<(), ErrorStack> {
        // SAFETY: `self.0` is the initialized HMAC_CTX this value owns, and `data` is valid for `data.len()` bytes.
        unsafe { cvt(ffi::HMAC_Update(self.0, data.as_ptr().cast(), data.len())) }
    }

    /// Finalizes the HMAC and returns the output.
    pub fn finalize(self) -> Result<Vec<u8>, ErrorStack> {
        // SAFETY: `self.0` is the initialized HMAC_CTX this value owns.
        let out_len = unsafe { ffi::HMAC_size(self.0) };
        let mut out = vec![0; out_len];
        // SAFETY: `out` holds `HMAC_size` bytes, the most `HMAC_Final` writes, and the length out-pointer may be null.
        unsafe {
            cvt(ffi::HMAC_Final(
                self.0,
                out.as_mut_ptr().cast(),
                core::ptr::null_mut(),
            ))?;
        }
        Ok(out)
    }
}

impl Drop for Hmac {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the HMAC_CTX this value owns from `HMAC_CTX_new`, freed once; `HMAC_CTX_free` accepts null.
        unsafe { ffi::HMAC_CTX_free(self.0) }
    }
}

#[cfg(test)]
mod tests {}
