use super::*;

fn read_head(fields: &[(&[u8], &[u8])], prevalidated: bool) -> Result<ResponseBlock, &'static str> {
    let mut state = ResponseState::Initial(0);
    let mut slab = BytesMut::new();
    let mut block = BlockReader::new(state, &mut slab);
    block.field(b":status", b"200", prevalidated);
    for &(name, value) in fields {
        block.field(name, value, prevalidated);
    }
    block.finish(&mut state)
}

#[test]
fn rejects_connection_specific_response_headers() {
    for (name, value) in [
        (&b"connection"[..], &b"close"[..]),
        (&b"keep-alive"[..], &b"timeout=5"[..]),
        (&b"proxy-connection"[..], &b"keep-alive"[..]),
        (&b"transfer-encoding"[..], &b"chunked"[..]),
        (&b"upgrade"[..], &b"websocket"[..]),
    ] {
        for prevalidated in [false, true] {
            let err = read_head(&[(name, value)], prevalidated)
                .err()
                .expect("connection-specific header must be rejected");
            assert_eq!(err, "response contains connection-specific fields");
        }
    }
}

#[test]
fn rejects_te_in_responses_because_only_requests_may_carry_it() {
    for prevalidated in [false, true] {
        let ok = read_head(
            &[
                (b"content-type", b"text/plain"),
                (b"etag", b"\"v1\""),
                (b"x-request-id", b"req-1"),
            ],
            prevalidated,
        );
        ok.expect("a head without trailers parses");

        for bad in [
            &b"trailers"[..],
            &b"Trailers"[..],
            &b"trailers, deflate"[..],
            &b"gzip"[..],
            &b""[..],
        ] {
            let err = read_head(&[(b"te", bad)], prevalidated)
                .err()
                .expect("a response te field must be rejected");
            assert_eq!(err, "response contains connection-specific fields");
        }
    }
}

#[test]
fn rejects_connection_specific_headers_in_trailers() {
    let mut state = ResponseState::Final;
    let mut slab = BytesMut::new();
    let mut block = BlockReader::new(state, &mut slab);
    block.field(b"connection", b"close", true);
    assert!(block.finish(&mut state).is_err());
}
