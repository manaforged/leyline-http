pub(crate) use leyline::testing::crypto::Sha256;

pub(crate) fn sha256(data: impl AsRef<[u8]>) -> [u8; 32] {
    leyline::testing::crypto::sha256(data.as_ref())
}

#[cfg(feature = "bench-internals")]
pub(crate) fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    leyline::testing::crypto::hex_encode(bytes.as_ref())
}

pub(crate) fn base64_encode(input: impl AsRef<[u8]>) -> String {
    leyline::testing::crypto::base64_encode(input.as_ref())
}
