use std::borrow::Borrow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;

use bytes::Bytes;

const INLINE_CAP: usize = 30;

#[derive(Clone)]
enum Inner {
    Inline { len: u8, buf: [u8; INLINE_CAP] },
    Heap(Bytes),
}

/// A header name or value as shared, validated UTF-8 bytes.
#[derive(Clone)]
pub struct HeaderStr(Inner);

impl Default for HeaderStr {
    fn default() -> Self {
        Self(Inner::Inline {
            len: 0,
            buf: [0; INLINE_CAP],
        })
    }
}

impl PartialEq for HeaderStr {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for HeaderStr {}

impl Hash for HeaderStr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl HeaderStr {
    /// Wraps a static string without copying it.
    pub fn from_static(s: &'static str) -> Self {
        Self(Inner::Heap(Bytes::from_static(s.as_bytes())))
    }

    pub(crate) fn from_u64(mut n: u64) -> Self {
        if n == 0 {
            return Self::from_static("0");
        }
        let mut tmp = [0u8; 20];
        let mut pos = tmp.len();
        while n > 0 {
            pos -= 1;
            tmp[pos] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        Self::from_inline_utf8(&tmp[pos..])
    }

    fn from_inline_utf8(bytes: &[u8]) -> Self {
        debug_assert!(bytes.len() <= INLINE_CAP);
        let mut buf = [0u8; INLINE_CAP];
        buf[..bytes.len()].copy_from_slice(bytes);
        Self(Inner::Inline {
            len: bytes.len() as u8,
            buf,
        })
    }

    /// Wraps bytes after checking they are UTF-8.
    pub fn from_utf8(bytes: Bytes) -> Result<Self, std::str::Utf8Error> {
        std::str::from_utf8(&bytes)?;
        Ok(Self(Inner::Heap(bytes)))
    }

    /// Returns the text.
    pub fn as_str(&self) -> &str {
        // SAFETY: every constructor validates (or is given pre-validated) UTF-8, so the bytes are always a valid `str`.
        unsafe { std::str::from_utf8_unchecked(self.as_bytes()) }
    }

    /// Returns the raw bytes.
    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            Inner::Inline { len, buf } => &buf[..usize::from(*len)],
            Inner::Heap(bytes) => bytes,
        }
    }
}

impl AsRef<[u8]> for HeaderStr {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl From<HeaderStr> for Bytes {
    fn from(s: HeaderStr) -> Self {
        match s.0 {
            Inner::Inline { len, buf } => Bytes::copy_from_slice(&buf[..usize::from(len)]),
            Inner::Heap(bytes) => bytes,
        }
    }
}

impl Deref for HeaderStr {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for HeaderStr {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for HeaderStr {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl From<String> for HeaderStr {
    fn from(s: String) -> Self {
        Self(Inner::Heap(Bytes::from(s)))
    }
}

impl From<&str> for HeaderStr {
    fn from(s: &str) -> Self {
        if s.len() <= INLINE_CAP {
            return Self::from_inline_utf8(s.as_bytes());
        }
        Self(Inner::Heap(Bytes::copy_from_slice(s.as_bytes())))
    }
}

impl PartialEq<str> for HeaderStr {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for HeaderStr {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for HeaderStr {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl fmt::Debug for HeaderStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for HeaderStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests;
