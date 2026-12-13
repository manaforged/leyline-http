use crate::bio::MemBioSlice;
use crate::error::ErrorStack;
use crate::ffi;
#[cfg(test)]
use crate::stack::StackRef;
#[cfg(test)]
use crate::x509::X509Object;
use crate::x509::X509Ref;
use crate::{cvt, cvt_p};
use foreign_types::{ForeignType, ForeignTypeRef};
use openssl_macros::corresponds;
use std::mem::ManuallyDrop;
use std::ptr;

foreign_type_and_impl_send_sync! {
    type CType = ffi::X509_STORE;
    fn drop = ffi::X509_STORE_free;

    pub struct X509StoreBuilder;
}

impl X509StoreBuilder {
    pub fn new() -> Result<X509StoreBuilder, ErrorStack> {
        // SAFETY: `X509_STORE_new` returns a new owned store or null, which `cvt_p` rejects.
        unsafe {
            ffi::init();

            cvt_p(ffi::X509_STORE_new()).map(|p| X509StoreBuilder::from_ptr(p))
        }
    }

    #[must_use]
    pub fn build(self) -> X509Store {
        X509Store(ManuallyDrop::new(self).0)
    }
}

impl X509StoreBuilderRef {
    #[corresponds(X509_STORE_add_cert)]
    pub fn add_cert(&mut self, cert: impl AsRef<X509Ref>) -> Result<(), ErrorStack> {
        let cert = cert.as_ref();
        // SAFETY: both pointers are live for the call, and the store takes its own reference to `cert`.
        unsafe { cvt(ffi::X509_STORE_add_cert(self.as_ptr(), cert.as_ptr())) }
    }

    #[corresponds(PEM_X509_INFO_read_bio)]
    pub fn add_pem(&mut self, pem: &[u8]) -> Result<usize, ErrorStack> {
        // SAFETY: `bio` borrows `pem` for the read; the returned X509_INFO stack is owned here, read
        // only at in-bounds indexes, then each element and the stack are freed once.
        unsafe {
            ffi::init();
            let bio = MemBioSlice::new(pem)?;
            let infos = cvt_p(ffi::PEM_X509_INFO_read_bio(
                bio.as_ptr(),
                ptr::null_mut(),
                None,
                ptr::null_mut(),
            ))?;
            let stack = infos.cast::<ffi::_STACK>();
            let mut added = Ok(0);
            for index in 0..ffi::sk_num(stack) {
                let info = ffi::sk_value(stack, index).cast::<ffi::X509_INFO>();
                added = added.and_then(|count| self.add_info(&*info).map(|more| count + more));
            }
            for index in 0..ffi::sk_num(stack) {
                ffi::X509_INFO_free(ffi::sk_value(stack, index).cast());
            }
            ffi::sk_free(stack);
            match added {
                Ok(0) => Err(ErrorStack::get()),
                other => other,
            }
        }
    }

    fn add_info(&mut self, info: &ffi::X509_INFO) -> Result<usize, ErrorStack> {
        let mut count = 0;
        if !info.x509.is_null() {
            // SAFETY: `info.x509` is a live certificate owned by the X509_INFO stack, and the store takes its own reference.
            cvt(unsafe { ffi::X509_STORE_add_cert(self.as_ptr(), info.x509) })?;
            count += 1;
        }
        if !info.crl.is_null() {
            // SAFETY: `info.crl` is a live CRL owned by the X509_INFO stack, and the store takes its own reference.
            cvt(unsafe { ffi::X509_STORE_add_crl(self.as_ptr(), info.crl) })?;
            count += 1;
        }
        Ok(count)
    }

    #[cfg(test)]
    pub fn objects_len(&self) -> usize {
        store_objects_len(self.as_ptr())
    }
}

foreign_type_and_impl_send_sync! {
    type CType = ffi::X509_STORE;
    fn drop = ffi::X509_STORE_free;

    pub struct X509Store;
}

impl ToOwned for X509StoreRef {
    type Owned = X509Store;

    fn to_owned(&self) -> X509Store {
        // SAFETY: `X509_STORE_up_ref` adds the reference that the new owned `X509Store` releases on drop.
        unsafe {
            ffi::X509_STORE_up_ref(self.as_ptr());
            X509Store::from_ptr(self.as_ptr())
        }
    }
}

impl Clone for X509Store {
    fn clone(&self) -> X509Store {
        (**self).to_owned()
    }
}

impl X509StoreRef {
    #[cfg(test)]
    #[must_use]
    pub fn objects_len(&self) -> usize {
        store_objects_len(self.as_ptr())
    }
}

/// Counts the objects in a live store; the caller holds a borrow of it.
#[cfg(test)]
fn store_objects_len(store: *mut ffi::X509_STORE) -> usize {
    // SAFETY: callers pass `as_ptr()` of a live store they borrow; `get0_objects` returns the store's
    // own stack, read only for its length before that borrow ends.
    unsafe { StackRef::<X509Object>::from_ptr(ffi::X509_STORE_get0_objects(store)).len() }
}

#[test]
#[allow(clippy::redundant_clone)]
#[should_panic = "Shared X509Store can't be mutated"]
fn set_cert_store_pevents_mutability() {
    use crate::ssl::*;

    let mut ctx = SslContext::builder(SslMethod::tls()).unwrap();
    let store = X509StoreBuilder::new().unwrap().build();

    ctx.set_cert_store(store.clone());

    let _aliased_store = ctx.cert_store_mut();
}
