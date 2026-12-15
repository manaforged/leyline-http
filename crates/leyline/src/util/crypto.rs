use leyline_bssl::hash::{Hasher, MessageDigest, hash as bssl_hash};

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Incremental SHA-256 hasher backed by BoringSSL.
pub struct Sha256 {
    inner: Hasher,
}

impl std::fmt::Debug for Sha256 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sha256").finish_non_exhaustive()
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    /// Creates a new SHA-256 hasher.
    pub fn new() -> Self {
        Self {
            inner: Hasher::new(MessageDigest::sha256()).expect("BoringSSL SHA-256 init"),
        }
    }

    /// Feeds `data` into the digest.
    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data).expect("BoringSSL SHA-256 update");
    }

    /// Returns the 32-byte SHA-256 digest.
    pub fn finalize(mut self) -> [u8; 32] {
        let digest = self.inner.finish().expect("BoringSSL SHA-256 finish");
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    pub(crate) fn finalize_hex(self) -> String {
        hex_encode(&self.finalize())
    }
}

/// Computes the 32-byte SHA-256 digest of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = bssl_hash(MessageDigest::sha256(), data).expect("BoringSSL SHA-256");
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&sha256(data))
}

#[cfg(feature = "websocket")]
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let digest = bssl_hash(MessageDigest::sha1(), data).expect("BoringSSL SHA-1");
    let mut out = [0u8; 20];
    out.copy_from_slice(&digest);
    out
}

pub(crate) fn md5_hex(data: &[u8]) -> String {
    let digest = bssl_hash(MessageDigest::md5(), data).expect("BoringSSL MD5");
    hex_encode(&digest)
}

pub(crate) fn sha512_256_hex(data: &[u8]) -> String {
    let digest = bssl_hash(MessageDigest::sha512_256(), data).expect("BoringSSL SHA-512/256");
    hex_encode(&digest)
}

/// Encodes `bytes` as lowercase hexadecimal.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX_LOWER[(b >> 4) as usize]);
        out.push(HEX_LOWER[(b & 0x0f) as usize]);
    }
    String::from_utf8(out).expect("hex digits are ASCII")
}

#[cfg(any(test, feature = "scrape", feature = "http3"))]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(any(test, feature = "scrape", feature = "http3"))]
pub(crate) fn hex_decode_byte(pair: &[u8]) -> Option<u8> {
    if pair.len() != 2 {
        return None;
    }
    Some((hex_nibble(pair[0])? << 4) | hex_nibble(pair[1])?)
}

#[cfg(any(test, feature = "http3"))]
pub(crate) fn hex_decode(input: &str) -> Result<Vec<u8>, &'static str> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err("odd hex length");
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.as_chunks::<2>().0 {
        let Some(b) = hex_decode_byte(chunk) else {
            return Err("invalid hex character");
        };
        out.push(b);
    }
    Ok(out)
}

/// Encodes `input` as standard padded Base64.
pub fn base64_encode_bytes(input: &[u8]) -> String {
    let mut out = Vec::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for c in chunks {
        let n = ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | (c[2] as u32);
        out.push(B64_ENC[((n >> 18) & 0x3f) as usize]);
        out.push(B64_ENC[((n >> 12) & 0x3f) as usize]);
        out.push(B64_ENC[((n >> 6) & 0x3f) as usize]);
        out.push(B64_ENC[(n & 0x3f) as usize]);
    }
    match rem {
        [a] => {
            let n = (*a as u32) << 16;
            out.push(B64_ENC[((n >> 18) & 0x3f) as usize]);
            out.push(B64_ENC[((n >> 12) & 0x3f) as usize]);
            out.push(b'=');
            out.push(b'=');
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(B64_ENC[((n >> 18) & 0x3f) as usize]);
            out.push(B64_ENC[((n >> 12) & 0x3f) as usize]);
            out.push(B64_ENC[((n >> 6) & 0x3f) as usize]);
            out.push(b'=');
        }
        _ => {}
    }
    String::from_utf8(out).expect("base64 output is ASCII")
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

pub(crate) fn base64_decode(input: &str) -> Result<Vec<u8>, &'static str> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err("invalid base64 length");
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let last = bytes.len() / 4 - 1;
    for (idx, c) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let a = b64_val(c[0]).ok_or("invalid base64 byte")?;
        let b = b64_val(c[1]).ok_or("invalid base64 byte")?;
        if c[2] == b'=' {
            if idx != last || c[3] != b'=' || (b & 0x0f) != 0 {
                return Err("invalid base64 padding");
            }
            out.push((a << 2) | (b >> 4));
            break;
        }
        let d = b64_val(c[2]).ok_or("invalid base64 byte")?;
        if c[3] == b'=' {
            if idx != last || (d & 0x03) != 0 {
                return Err("invalid base64 padding");
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (d >> 2));
            break;
        }
        let e = b64_val(c[3]).ok_or("invalid base64 byte")?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (d >> 2));
        out.push((d << 6) | e);
    }
    Ok(out)
}

pub(crate) fn fill_random(buf: &mut [u8]) {
    leyline_bssl::rand::fill(buf).expect("BoringSSL RAND_bytes");
}

pub(crate) fn random_bytes(len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    fill_random(&mut out);
    out
}

pub(crate) fn random_u64() -> u64 {
    let mut buf = [0u8; 8];
    fill_random(&mut buf);
    u64::from_ne_bytes(buf)
}

#[cfg(any(test, feature = "http3"))]
pub(crate) fn random_u32() -> u32 {
    let mut buf = [0u8; 4];
    fill_random(&mut buf);
    u32::from_ne_bytes(buf)
}

#[cfg(any(test, feature = "http3"))]
pub(crate) fn random_below(upper: u64) -> u64 {
    debug_assert!(upper > 0);
    if upper <= 1 {
        return 0;
    }
    let threshold = u64::MAX - (u64::MAX % upper);
    loop {
        let v = random_u64();
        if v < threshold {
            return v % upper;
        }
    }
}

#[cfg(any(test, feature = "http3"))]
pub(crate) fn random_usize_below(upper: usize) -> usize {
    random_below(upper as u64) as usize
}

#[cfg(any(test, feature = "http3"))]
pub(crate) fn random_range_inclusive(lo: u64, hi: u64) -> u64 {
    debug_assert!(lo <= hi);
    let span = hi - lo;
    if span == u64::MAX {
        return random_u64();
    }
    lo + random_below(span + 1)
}

#[cfg(any(test, feature = "http3"))]
pub(crate) fn shuffle<T>(slice: &mut [T]) {
    for i in (1..slice.len()).rev() {
        let j = random_usize_below(i + 1);
        slice.swap(i, j);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_known_answer_vectors() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha512_256_hex(b"abc"),
            "53048e2681941ef99b2e29b76b4c7dabe4c2d0c634fc6d46e0e2f13107e7af23"
        );
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        let mut h = Sha256::new();
        h.update(b"a");
        h.update(b"bc");
        assert_eq!(h.finalize(), sha256(b"abc"));
    }

    #[test]
    fn hex_round_trip_and_errors() {
        let raw = [0x00, 0x0f, 0x10, 0xab, 0xff];
        let enc = hex_encode(&raw);
        assert_eq!(enc, "000f10abff");
        assert_eq!(hex_decode(&enc).unwrap(), raw);
        assert_eq!(hex_decode("000F10ABFF").unwrap(), raw);
        let _ = hex_decode("abc").unwrap_err();
        let _ = hex_decode("zz").unwrap_err();
    }

    #[test]
    fn base64_round_trip_and_padding() {
        for (plain, expected) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode_bytes(plain), expected);
            assert_eq!(base64_decode(expected).unwrap(), plain);
        }
        let _ = base64_decode("Zg=").unwrap_err();
        let _ = base64_decode("Zh==").unwrap_err();
        let _ = base64_decode("Zm9=").unwrap_err();
    }
}
