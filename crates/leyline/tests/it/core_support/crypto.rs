use leyline_bssl::hash::{Hasher, MessageDigest, hash as bssl_hash};

pub(crate) fn sha256(data: impl AsRef<[u8]>) -> [u8; 32] {
    let digest = bssl_hash(MessageDigest::sha256(), data.as_ref()).expect("sha256");
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub(crate) struct Sha256(Hasher);

impl Sha256 {
    pub(crate) fn new() -> Self {
        Self(Hasher::new(MessageDigest::sha256()).expect("sha256 init"))
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        self.0.update(data).expect("sha256 update");
    }

    pub(crate) fn finalize(mut self) -> [u8; 32] {
        let digest = self.0.finish().expect("sha256 finish");
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }
}

#[cfg(feature = "bench-internals")]
pub(crate) fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = bytes.as_ref();
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
    String::from_utf8(out).expect("ascii")
}

pub(crate) fn base64_encode(input: impl AsRef<[u8]>) -> String {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let input = input.as_ref();
    let mut out = Vec::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for c in chunks {
        let n = ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | (c[2] as u32);
        out.push(B64[((n >> 18) & 0x3f) as usize]);
        out.push(B64[((n >> 12) & 0x3f) as usize]);
        out.push(B64[((n >> 6) & 0x3f) as usize]);
        out.push(B64[(n & 0x3f) as usize]);
    }
    match rem {
        [a] => {
            let n = (*a as u32) << 16;
            out.push(B64[((n >> 18) & 0x3f) as usize]);
            out.push(B64[((n >> 12) & 0x3f) as usize]);
            out.push(b'=');
            out.push(b'=');
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(B64[((n >> 18) & 0x3f) as usize]);
            out.push(B64[((n >> 12) & 0x3f) as usize]);
            out.push(B64[((n >> 6) & 0x3f) as usize]);
            out.push(b'=');
        }
        _ => {}
    }
    String::from_utf8(out).expect("ascii")
}
