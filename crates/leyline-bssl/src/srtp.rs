use crate::ffi;
use crate::stack::Stackable;
use foreign_types::ForeignTypeRef;
use libc::c_ulong;
use std::ffi::CStr;
use std::str;

/// fake free method, since SRTP_PROTECTION_PROFILE is static
unsafe fn free(_profile: *mut ffi::SRTP_PROTECTION_PROFILE) {}

foreign_type_and_impl_send_sync! {
    type CType = ffi::SRTP_PROTECTION_PROFILE;
    fn drop = free;

    pub struct SrtpProtectionProfile;
}

impl Stackable for SrtpProtectionProfile {
    type StackType = ffi::stack_st_SRTP_PROTECTION_PROFILE;
}

impl SrtpProtectionProfileRef {
    #[must_use]
    pub fn id(&self) -> SrtpProfileId {
        // SAFETY: `self.as_ptr()` points at one of BoringSSL's static SRTP profile entries, never freed.
        SrtpProfileId::from_raw(unsafe { (*self.as_ptr()).id })
    }

    #[must_use]
    pub fn name(&self) -> &'static str {
        // SAFETY: the profile is a static BoringSSL entry whose `name` is a static NUL-terminated literal, so `'static` holds.
        unsafe { CStr::from_ptr((*self.as_ptr()).name.cast()) }
            .to_str()
            .expect("should be UTF-8")
    }
}

/// An identifier of an SRTP protection profile.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct SrtpProfileId(c_ulong);

impl SrtpProfileId {
    /// Creates a `SrtpProfileId` from an integer representation.
    #[must_use]
    pub fn from_raw(value: c_ulong) -> SrtpProfileId {
        SrtpProfileId(value)
    }

    /// Returns the integer representation of `SrtpProfileId`.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    #[must_use]
    pub fn as_raw(&self) -> c_ulong {
        self.0
    }
}
