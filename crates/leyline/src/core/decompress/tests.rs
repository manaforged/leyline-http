use super::*;
use http::{HeaderName, HeaderValue};
#[cfg(all(feature = "compression-gzip", feature = "compression-brotli"))]
use std::io::Read;
#[cfg(feature = "compression-gzip")]
use std::io::Write;

#[cfg(all(feature = "compression-gzip", feature = "compression-brotli"))]
#[test]
fn decompress_multi_encoding_in_reverse_order() {
    let body = b"browser-shaped bytes";

    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(body).unwrap();
    let gzip_body = gzip.finish().unwrap();

    let mut br = brotli::CompressorReader::new(&gzip_body[..], 4096, 5, 22);
    let mut encoded = Vec::new();
    br.read_to_end(&mut encoded).unwrap();

    let (decoded, decoded_flag) = decompress_body(
        encoded,
        &Codings::Listed(vec![Encoding::Gzip, Encoding::Brotli]),
        &BodyRules::default(),
    )
    .unwrap();
    assert!(decoded_flag);
    assert_eq!(decoded, body);
}

#[cfg(not(feature = "compression-gzip"))]
#[test]
fn gzip_without_feature_is_an_error() {
    let err = decompress_body(
        vec![0x1f, 0x8b],
        &Codings::Listed(vec![Encoding::Gzip]),
        &BodyRules::default(),
    )
    .expect_err("disabled response codec must fail");
    assert_eq!(err.kind(), crate::error::Kind::Decode, "got: {err:?}");
}

#[cfg(not(feature = "compression-brotli"))]
#[test]
fn brotli_without_feature_is_an_error() {
    let err = decompress_body(
        vec![0x0b],
        &Codings::Listed(vec![Encoding::Brotli]),
        &BodyRules::default(),
    )
    .expect_err("disabled response codec must fail");
    assert_eq!(err.kind(), crate::error::Kind::Decode, "got: {err:?}");
}

#[cfg(not(feature = "compression-deflate"))]
#[test]
fn deflate_without_feature_is_an_error() {
    let err = decompress_body(
        vec![0x78, 0x9c],
        &Codings::Listed(vec![Encoding::Deflate]),
        &BodyRules::default(),
    )
    .expect_err("disabled response codec must fail");
    assert_eq!(err.kind(), crate::error::Kind::Decode, "got: {err:?}");
}

#[cfg(not(feature = "compression-zstd"))]
#[test]
fn zstd_without_feature_is_an_error() {
    let err = decompress_body(
        vec![0x28, 0xb5],
        &Codings::Listed(vec![Encoding::Zstd]),
        &BodyRules::default(),
    )
    .expect_err("disabled response codec must fail");
    assert_eq!(err.kind(), crate::error::Kind::Decode, "got: {err:?}");
}

#[cfg(feature = "compression-gzip")]
#[test]
fn decompress_and_strip_drops_stale_framing_headers() {
    let body = b"browser-shaped bytes";
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(body).unwrap();
    let gzip_body = gzip.finish().unwrap();

    let headers = vec![
        (
            HeaderName::from_static("content-encoding"),
            HeaderValue::from_static("gzip"),
        ),
        (
            HeaderName::from_static("content-length"),
            HeaderValue::from(gzip_body.len()),
        ),
        (
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/plain"),
        ),
    ];
    let (decoded, headers) = decompress_and_strip(
        gzip_body,
        headers.into_iter().collect(),
        &BodyRules::default(),
    )
    .unwrap();

    assert_eq!(decoded, body);
    assert!(!headers.contains_key("content-encoding"));
    assert!(!headers.contains_key("content-length"));
    assert!(
        headers
            .iter()
            .any(|(k, v)| *k == "content-type" && v == "text/plain")
    );
}

#[test]
fn decompress_and_strip_preserves_headers_when_not_decoded() {
    let headers = vec![
        (
            HeaderName::from_static("content-length"),
            HeaderValue::from_static("5"),
        ),
        (
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/plain"),
        ),
    ];
    let (body, out) = decompress_and_strip(
        b"plain".to_vec(),
        headers.clone().into_iter().collect(),
        &BodyRules::default(),
    )
    .unwrap();
    assert_eq!(body, b"plain");
    assert_eq!(out, headers.into_iter().collect::<http::HeaderMap>());
}

#[cfg(feature = "compression-deflate")]
#[test]
fn zlib_with_a_small_window_decodes_when_the_header_is_split() {
    let zlib_13_bit_window = crate::util::crypto::hex_decode(
        "58854b2aca2f2f4e2dd22dce482c484d5148aa2c492d56481a7c820060c74069",
    )
    .unwrap();
    let mut decoder = Decoder::new(
        &Codings::Listed(vec![Encoding::Deflate]),
        &BodyRules::default(),
    )
    .unwrap()
    .unwrap();
    let mut out = Vec::new();
    for byte in &zlib_13_bit_window {
        decoder.feed(std::slice::from_ref(byte), &mut out).unwrap();
    }
    decoder.finish(&mut out).unwrap();
    assert_eq!(out, b"browser-shaped bytes ".repeat(8));
}

#[cfg(feature = "compression-zstd")]
#[test]
fn zstd_rejects_a_window_over_eight_mib() {
    let encode = |window_log: u32| {
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), 3).unwrap();
        encoder
            .set_parameter(zstd::stream::raw::CParameter::WindowLog(window_log))
            .unwrap();
        encoder.include_contentsize(false).unwrap();
        encoder.write_all(b"hello").unwrap();
        encoder.finish().unwrap()
    };
    let rules = BodyRules::default();
    assert_eq!(
        decompress_body(encode(23), &Codings::Listed(vec![Encoding::Zstd]), &rules)
            .unwrap()
            .0,
        b"hello"
    );
    decompress_body(encode(24), &Codings::Listed(vec![Encoding::Zstd]), &rules).unwrap_err();
}
