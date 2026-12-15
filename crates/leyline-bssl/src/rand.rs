use crate::cvt;
use crate::error::ErrorStack;
use crate::ffi;

/// Fills `buf` with cryptographically strong random bytes from BoringSSL.
pub fn fill(buf: &mut [u8]) -> Result<(), ErrorStack> {
    if buf.is_empty() {
        return Ok(());
    }
    ffi::init();
    // SAFETY: `buf` is a valid mutable slice of `buf.len()` bytes; `RAND_bytes` writes at most `len` bytes.
    unsafe { cvt(ffi::RAND_bytes(buf.as_mut_ptr(), buf.len())) }
}

#[cfg(test)]
mod tests {
    use super::fill;

    #[test]
    fn fill_writes_random_bytes() {
        let mut empty = [];
        fill(&mut empty).unwrap();
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        fill(&mut a).unwrap();
        fill(&mut b).unwrap();
        assert_ne!(a, [0u8; 32]);
        assert_ne!(a, b);
    }
}
