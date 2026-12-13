use crate::ffi::{
    self, BIO_clear_retry_flags, BIO_new, BIO_set_retry_read, BIO_set_retry_write, BIO,
    BIO_CTRL_DGRAM_QUERY_MTU, BIO_CTRL_FLUSH,
};
use libc::{c_char, c_int, c_long, c_void, strlen};
use std::any::Any;
use std::io;
use std::io::prelude::*;
use std::ptr;
use std::slice;

use crate::util::catch_unwind_ffi;

use crate::cvt_p;
use crate::error::ErrorStack;
use crate::foreign_types::ForeignTypeRef;
use crate::ssl::{Ssl, SslStream};
use std::mem::ManuallyDrop;

pub struct StreamState<S> {
    pub stream: S,
    pub error: Option<io::Error>,
    pub panic: Option<Box<dyn Any + Send>>,
    pub dtls_mtu_size: c_long,
}

pub struct BioMethod(BIO_METHOD);

impl BioMethod {
    fn new<S: Read + Write>() -> BioMethod {
        BioMethod(BIO_METHOD::new::<S>())
    }
}

// SAFETY: the wrapped BIO_METHOD is fully initialized in `new` and only read afterwards, so shared access from many threads is sound.
unsafe impl Sync for BioMethod {}
// SAFETY: the BIO_METHOD heap allocation has no thread affinity and is freed once by whichever thread drops the owner.
unsafe impl Send for BioMethod {}

pub fn new<S: Read + Write>(stream: S) -> Result<(*mut BIO, BioMethod), ErrorStack> {
    let method = BioMethod::new::<S>();

    let state = Box::new(StreamState {
        stream,
        error: None,
        panic: None,
        dtls_mtu_size: 0,
    });

    // SAFETY: `method` outlives the BIO because it is returned beside it; the BIO takes ownership of the boxed `StreamState<S>`, which `destroy::<S>` frees with the same type.
    unsafe {
        let bio = cvt_p(BIO_new(method.0.get()))?;
        BIO_set_data(bio, Box::into_raw(state).cast());
        BIO_set_init(bio, 1);

        Ok((bio, method))
    }
}

pub unsafe fn take_error<S>(bio: *mut BIO) -> Option<io::Error> {
    // SAFETY: the caller passes a BIO built by `new::<S>` whose data is a live `StreamState<S>`.
    unsafe {
        let state = state::<S>(bio);
        state.error.take()
    }
}

pub unsafe fn take_panic<S>(bio: *mut BIO) -> Option<Box<dyn Any + Send>> {
    // SAFETY: the caller passes a BIO built by `new::<S>` whose data is a live `StreamState<S>`.
    unsafe {
        let state = state::<S>(bio);
        state.panic.take()
    }
}

pub unsafe fn get_ref<'a, S: 'a>(bio: *mut BIO) -> &'a S {
    // SAFETY: the caller passes a BIO built by `new::<S>` and keeps it alive, with no mutable alias, for `'a`.
    unsafe { &state(bio).stream }
}

pub unsafe fn get_mut<'a, S: 'a>(bio: *mut BIO) -> &'a mut S {
    // SAFETY: the caller passes a BIO built by `new::<S>` and keeps it alive, with no other alias, for `'a`.
    unsafe { &mut state(bio).stream }
}

pub unsafe extern "C" fn take_stream<S>(bio: *mut BIO) -> S {
    assert!(!bio.is_null());
    // SAFETY: `bio` is non-null and built by `new::<S>`, so its non-null data is the `Box<StreamState<S>>` from `new`; it is cleared so `destroy` does not free it again.
    unsafe {
        let data = BIO_get_data(bio);

        assert!(!data.is_null());

        let state = Box::<StreamState<S>>::from_raw(data.cast());

        BIO_set_data(bio, ptr::null_mut());

        state.stream
    }
}

unsafe fn state<'a, S: 'a>(bio: *mut BIO) -> &'a mut StreamState<S> {
    // SAFETY: the caller passes a live BIO built by `new::<S>`, so non-null data (asserted) is its `StreamState<S>`, unaliased for `'a`.
    unsafe {
        let data = BIO_get_data(bio).cast::<StreamState<S>>();

        assert!(!data.is_null());

        &mut *data
    }
}

unsafe extern "C" fn bwrite<S: Write>(bio: *mut BIO, buf: *const c_char, len: c_int) -> c_int {
    // SAFETY: BoringSSL calls this only on BIOs of the `BIO_METHOD::new::<S>` method, so `bio` holds a `StreamState<S>`, and `buf` is readable for `len` bytes (non-negative after the check).
    unsafe {
        BIO_clear_retry_flags(bio);

        let Ok(len) = usize::try_from(len) else {
            return -1;
        };

        let state = state::<S>(bio);
        let buf = slice::from_raw_parts(buf.cast(), len);

        match catch_unwind_ffi(|| state.stream.write(buf)) {
            Ok(Ok(len)) => len as c_int,
            Ok(Err(err)) => {
                if retriable_error(&err) {
                    BIO_set_retry_write(bio);
                }
                state.error = Some(err);
                -1
            }
            Err(err) => {
                state.panic = Some(err);
                -1
            }
        }
    }
}

unsafe extern "C" fn bread<S: Read>(bio: *mut BIO, buf: *mut c_char, len: c_int) -> c_int {
    // SAFETY: BoringSSL calls this only on BIOs of the `BIO_METHOD::new::<S>` method, so `bio` holds a `StreamState<S>`, and `buf` is writable for `len` bytes (non-negative after the check).
    unsafe {
        BIO_clear_retry_flags(bio);

        let Ok(len) = usize::try_from(len) else {
            return -1;
        };

        let state = state::<S>(bio);
        let buf = slice::from_raw_parts_mut(buf.cast(), len);

        match catch_unwind_ffi(|| state.stream.read(buf)) {
            Ok(Ok(len)) => len as c_int,
            Ok(Err(err)) => {
                if retriable_error(&err) {
                    BIO_set_retry_read(bio);
                }
                state.error = Some(err);
                -1
            }
            Err(err) => {
                state.panic = Some(err);
                -1
            }
        }
    }
}

#[allow(clippy::match_like_matches_macro)]
fn retriable_error(err: &io::Error) -> bool {
    match err.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::NotConnected => true,
        _ => false,
    }
}

unsafe extern "C" fn bputs<S: Write>(bio: *mut BIO, s: *const c_char) -> c_int {
    // SAFETY: BoringSSL passes a NUL-terminated `s`, so `strlen(s)` bytes are readable, and `bio` is one of this method's BIOs.
    unsafe { bwrite::<S>(bio, s, strlen(s) as c_int) }
}

unsafe extern "C" fn ctrl<S: Write>(
    bio: *mut BIO,
    cmd: c_int,
    _num: c_long,
    _ptr: *mut c_void,
) -> c_long {
    // SAFETY: BoringSSL calls this only on BIOs of the `BIO_METHOD::new::<S>` method, so `bio` holds a live `StreamState<S>`.
    unsafe {
        let state = state::<S>(bio);

        if cmd == BIO_CTRL_FLUSH {
            BIO_clear_retry_flags(bio);
            match catch_unwind_ffi(|| state.stream.flush()) {
                Ok(Ok(())) => 1,
                Ok(Err(err)) => {
                    if retriable_error(&err) {
                        BIO_set_retry_write(bio);
                    }
                    state.error = Some(err);
                    0
                }
                Err(err) => {
                    state.panic = Some(err);
                    0
                }
            }
        } else if cmd == BIO_CTRL_DGRAM_QUERY_MTU {
            state.dtls_mtu_size
        } else {
            0
        }
    }
}

unsafe extern "C" fn create(bio: *mut BIO) -> c_int {
    // SAFETY: BoringSSL calls `create` with the freshly allocated, valid BIO; the setters only write its fields.
    unsafe {
        BIO_set_init(bio, 0);
        BIO_set_num(bio, 0);
        BIO_set_data(bio, ptr::null_mut());
        BIO_set_flags(bio, 0);
        1
    }
}

unsafe extern "C" fn destroy<S>(bio: *mut BIO) -> c_int {
    if bio.is_null() {
        return 0;
    }

    // SAFETY: `bio` is non-null and of this method, so non-null data is the `Box<StreamState<S>>` from `new`, freed once and then cleared.
    unsafe {
        let data = BIO_get_data(bio);

        if !data.is_null() {
            drop(Box::<StreamState<S>>::from_raw(data.cast()));
            BIO_set_data(bio, ptr::null_mut());
        }

        BIO_set_init(bio, 0);
        1
    }
}

use crate::ffi::{BIO_get_data, BIO_set_data, BIO_set_flags, BIO_set_init};

#[allow(bad_style)]
unsafe fn BIO_set_num(_bio: *mut ffi::BIO, _num: c_int) {}

#[allow(bad_style, clippy::upper_case_acronyms)]
struct BIO_METHOD(*mut ffi::BIO_METHOD);

impl BIO_METHOD {
    fn new<S: Read + Write>() -> BIO_METHOD {
        // SAFETY: the name is a static C string; `ptr` is asserted non-null and owned by `ret`, and each callback has the signature `bio_method_st` expects for type `S`.
        unsafe {
            let ptr = ffi::BIO_meth_new(ffi::BIO_TYPE_NONE, c"rust".as_ptr().cast());
            assert!(!ptr.is_null());
            let ret = BIO_METHOD(ptr);
            assert!(ffi::BIO_meth_set_write(ptr, Some(bwrite::<S>)) != 0);
            assert!(ffi::BIO_meth_set_read(ptr, Some(bread::<S>)) != 0);
            assert!(ffi::BIO_meth_set_puts(ptr, Some(bputs::<S>)) != 0);
            assert!(ffi::BIO_meth_set_ctrl(ptr, Some(ctrl::<S>)) != 0);
            assert!(ffi::BIO_meth_set_create(ptr, Some(create)) != 0);
            assert!(ffi::BIO_meth_set_destroy(ptr, Some(destroy::<S>)) != 0);
            ret
        }
    }

    fn get(&self) -> *mut ffi::BIO_METHOD {
        self.0
    }
}

impl Drop for BIO_METHOD {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the owned non-null method from `BIO_meth_new`, freed once; BIOs using it are freed before their `BioMethod` owner.
        unsafe {
            ffi::BIO_meth_free(self.0);
        }
    }
}

impl<S> SslStream<S> {
    /// Detaches the stream from the SSL and returns both; the SSL keeps no I/O of its own.
    #[must_use]
    pub fn detach(self) -> (S, Ssl) {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` is never dropped, so the stream, SSL, and BIO method each leave it once.
        unsafe {
            let stream = take_stream::<S>(this.ssl.get_raw_rbio());
            ffi::SSL_set_bio(this.ssl.as_ptr(), ptr::null_mut(), ptr::null_mut());
            let ssl = ManuallyDrop::take(&mut this.ssl);
            ManuallyDrop::drop(&mut this.method);
            (stream, ssl)
        }
    }
}
