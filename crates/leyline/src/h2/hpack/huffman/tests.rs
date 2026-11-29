use super::*;

#[test]
fn encode_www_example_com() {
    let mut dst = Vec::new();
    encode(b"www.example.com", &mut dst);
    assert_eq!(
        dst,
        vec![
            0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff
        ]
    );
}

#[test]
fn decode_www_example_com() {
    let encoded = vec![
        0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff,
    ];
    let decoded = decode(&encoded).unwrap();
    assert_eq!(decoded, b"www.example.com");
}

#[test]
fn roundtrip_ascii() {
    for s in &[
        b"hello" as &[u8],
        b"GET",
        b"/index.html",
        b"Mozilla/5.0",
        b"text/html",
        b"application/json",
        b"gzip, deflate, br",
    ] {
        let mut encoded = Vec::new();
        encode(s, &mut encoded);
        let decoded = decode(&encoded).unwrap();
        assert_eq!(
            &decoded,
            s,
            "roundtrip failed for {:?}",
            std::str::from_utf8(s)
        );
    }
}

#[test]
fn roundtrip_all_bytes() {
    for byte in 0u8..=255 {
        let input = [byte];
        let mut encoded = Vec::new();
        encode(&input, &mut encoded);
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded, input, "roundtrip failed for byte {byte}");
    }
}

#[test]
fn roundtrip_all_byte_pairs() {
    let mut encoded = Vec::new();
    for a in 0u8..=255 {
        for b in 0u8..=255 {
            encoded.clear();
            let input = [a, b];
            encode(&input, &mut encoded);
            let decoded = decode(&encoded).unwrap();
            assert_eq!(decoded, input, "roundtrip failed for [{a}, {b}]");
        }
    }
}

#[test]
fn roundtrip_realistic_headers() {
    for s in &[
            b"Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36" as &[u8],
            b"text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
            b"https://www.example.com/path/to/resource?query=value&other=thing",
            b"gzip, deflate, br, zstd",
        ] {
            let mut encoded = Vec::new();
            encode(s, &mut encoded);
            let decoded = decode(&encoded).unwrap();
            assert_eq!(&decoded, s, "roundtrip failed for {:?}", std::str::from_utf8(s));
        }
}

#[test]
fn roundtrip_control_chars() {
    let input = b"\r\n\r\n";
    let mut encoded = Vec::new();
    encode(input, &mut encoded);
    let decoded = decode(&encoded).unwrap();
    assert_eq!(decoded, input);
}

#[test]
fn encoded_len_shorter_than_raw() {
    let s = b"www.example.com";
    assert!(encoded_len(s) < s.len());
}

#[test]
fn empty_input() {
    let mut encoded = Vec::new();
    encode(b"", &mut encoded);
    assert!(encoded.is_empty());

    let decoded = decode(&encoded).unwrap();
    assert!(decoded.is_empty());
}

#[test]
fn rejects_bad_padding() {
    let result = decode(&[0x00]);
    result.expect_err("expected Err");
}

fn reference_decode_rfc7541(src: &[u8]) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let mut bits: u64 = 0;
    let mut nbits: u8 = 0;
    for &byte in src {
        for shift in (0..8).rev() {
            bits = (bits << 1) | u64::from((byte >> shift) & 1);
            nbits += 1;
            if let Some(sym) = HUFFMAN_TABLE
                .iter()
                .position(|&(code, len)| len == nbits && u64::from(code) == bits)
            {
                if sym == 256 {
                    return Err(());
                }
                out.push(sym as u8);
                bits = 0;
                nbits = 0;
            } else if nbits > 30 {
                return Err(());
            }
        }
    }
    if nbits > 7 || (nbits > 0 && bits != (1u64 << nbits) - 1) {
        return Err(());
    }
    Ok(out)
}

#[test]
fn huffman_decode_matches_rfc7541_reference_exhaustively_for_all_1_and_2_byte_inputs() {
    for b in 0u8..=255 {
        let got = decode(&[b]).ok();
        let want = reference_decode_rfc7541(&[b]).ok();
        assert_eq!(got, want, "1-byte mismatch at {b:#04x}");
    }
    for word in 0u16..=u16::MAX {
        let bytes = word.to_be_bytes();
        let got = decode(&bytes).ok();
        let want = reference_decode_rfc7541(&bytes).ok();
        assert_eq!(got, want, "2-byte mismatch at {word:#06x}");
    }
}

#[test]
fn decode_table_covers_all_symbols() {
    let table = decode_table();
    let total_symbols: usize = table.by_length.iter().map(|b| b.len()).sum();
    assert_eq!(
        total_symbols, 257,
        "decode table must cover all 257 symbols"
    );
}

#[test]
fn roundtrip_long_codes_across_refill_boundary() {
    let high_bytes: Vec<u8> = (0xF0u8..=0xFF).cycle().take(128).collect();
    let mut encoded = Vec::new();
    encode(&high_bytes, &mut encoded);
    let decoded = decode(&encoded).expect("decode long-code stream");
    assert_eq!(decoded, high_bytes);

    let mut mixed = Vec::new();
    for b in 0u8..=255 {
        mixed.push(b'a');
        mixed.push(b);
        mixed.push(0xFF);
    }
    encoded.clear();
    encode(&mixed, &mut encoded);
    let decoded = decode(&encoded).expect("decode mixed short/long stream");
    assert_eq!(decoded, mixed);
}

#[test]
fn rejects_mid_stream_eos() {
    let mid_stream = [0x1f, 0xff, 0xff, 0xff, 0xe3];
    let err = decode(&mid_stream).expect_err("mid-stream EOS must be rejected");
    assert_eq!(err, "EOS symbol in Huffman stream");

    let bare_eos = [0xff, 0xff, 0xff, 0xff];
    let err = decode(&bare_eos).expect_err("bare EOS must be rejected");
    assert_eq!(err, "EOS symbol in Huffman stream");
}
