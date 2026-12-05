use crate::error::ErrorStack;
use foreign_types::{ForeignType, ForeignTypeRef};
use libc::{c_char, c_int, c_void};
use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::slice;

/// Wraps a user-supplied callback and a slot for panics thrown inside the callback (while FFI
/// frames are on the stack).
///
/// When dropped, checks if the callback has panicked, and resumes unwinding if so.
pub struct CallbackState<F> {
    /// The user callback. Taken out of the `Option` when called.
    cb: Option<F>,
    /// If the callback panics, we place the panic object here, to be re-thrown once OpenSSL
    /// returns.
    panic: Option<Box<dyn Any + Send + 'static>>,
}

impl<F> CallbackState<F> {
    pub fn new(callback: F) -> Self {
        CallbackState {
            cb: Some(callback),
            panic: None,
        }
    }
}

impl<F> Drop for CallbackState<F> {
    fn drop(&mut self) {
        if let Some(panic) = self.panic.take() {
            panic::resume_unwind(panic);
        }
    }
}

/// Runs `f` inside `catch_unwind` at an FFI boundary.
pub(crate) fn catch_unwind_ffi<T>(f: impl FnOnce() -> T) -> std::thread::Result<T> {
    panic::catch_unwind(AssertUnwindSafe(f))
}

/// Password callback function, passed to private key loading functions.
///
/// `cb_state` is expected to be a pointer to a `CallbackState`.
pub unsafe extern "C" fn invoke_passwd_cb<F>(
    buf: *mut c_char,
    size: c_int,
    _rwflag: c_int,
    cb_state: *mut c_void,
) -> c_int
where
    F: FnOnce(&mut [u8]) -> Result<usize, ErrorStack>,
{
    // SAFETY: the caller registers `cb_state` as a live `CallbackState<F>` for this call, and BoringSSL passes `buf` writable for `size` bytes.
    unsafe {
        let callback = &mut *cb_state.cast::<CallbackState<F>>();

        let result = catch_unwind_ffi(|| {
            let pass_slice = slice::from_raw_parts_mut(buf.cast::<u8>(), size as usize);
            match callback.cb.take() {
                Some(cb) => cb(pass_slice),
                None => Err(ErrorStack::internal_error_str(
                    "password callback invoked more than once",
                )),
            }
        });

        match result {
            Ok(Ok(len)) => len as c_int,
            Ok(Err(err)) => {
                err.put();
                0
            }
            Err(err) => {
                callback.panic = Some(err);
                0
            }
        }
    }
}

#[allow(dead_code)]
pub trait ForeignTypeExt: ForeignType {
    unsafe fn from_ptr_opt(ptr: *mut Self::CType) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            // SAFETY: `ptr` is non-null here, and the caller guarantees it is an owned, valid `Self::CType`.
            Some(unsafe { Self::from_ptr(ptr) })
        }
    }
}
impl<FT: ForeignType> ForeignTypeExt for FT {}

pub trait ForeignTypeRefExt: ForeignTypeRef {
    unsafe fn from_const_ptr<'a>(ptr: *const Self::CType) -> &'a Self {
        // SAFETY: the caller guarantees `ptr` is valid for `'a`; the returned shared reference never writes through the cast-away const.
        unsafe { Self::from_ptr(ptr.cast_mut()) }
    }

    unsafe fn from_const_ptr_opt<'a>(ptr: *const Self::CType) -> Option<&'a Self> {
        if ptr.is_null() {
            None
        } else {
            // SAFETY: `ptr` is non-null here, and the caller guarantees it is valid for `'a`.
            Some(unsafe { Self::from_const_ptr(ptr.cast_mut()) })
        }
    }
}
impl<FT: ForeignTypeRef> ForeignTypeRefExt for FT {}
