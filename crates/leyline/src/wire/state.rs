use bytes::BytesMut;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

use super::fields::pack_field;
use super::{Fields, Seen};

/// The most informational (1xx) responses leyline reads before the final one.
const MAX_INFORMATIONAL: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResponseState {
    Initial(usize),
    Final,
    Trailers,
}

impl Default for ResponseState {
    fn default() -> Self {
        Self::Initial(0)
    }
}

impl ResponseState {
    pub(crate) fn head(&mut self, status: StatusCode) -> Result<(), &'static str> {
        let Self::Initial(informational) = self else {
            return Err("response head arrived after a final response head");
        };
        if status == StatusCode::SWITCHING_PROTOCOLS {
            return Err("status 101 is forbidden");
        }
        if status.is_informational() {
            if *informational >= MAX_INFORMATIONAL {
                return Err("too many informational responses");
            }
            *informational += 1;
        } else {
            *self = Self::Final;
        }
        Ok(())
    }

    pub(crate) fn trailers(&mut self) -> Result<(), &'static str> {
        match self {
            Self::Final => {
                *self = Self::Trailers;
                Ok(())
            }
            Self::Initial(_) => Err("response trailers arrived before a final response head"),
            Self::Trailers => Err("response contains headers after trailers"),
        }
    }

    pub(crate) fn data(self) -> Result<(), &'static str> {
        match self {
            Self::Final => Ok(()),
            Self::Initial(_) => Err("response DATA arrived before a final response head"),
            Self::Trailers => Err("response DATA arrived after trailers"),
        }
    }

    pub(crate) fn finish(self) -> Result<(), &'static str> {
        match self {
            Self::Initial(_) => Err("response ended before a final response head"),
            Self::Final | Self::Trailers => Ok(()),
        }
    }
}

/// One response header block as h2 and h3 deliver it.
pub(crate) enum ResponseBlock {
    Informational {
        status: StatusCode,
        headers: Fields,
    },
    Final {
        status: StatusCode,
        headers: Fields,
        length: Option<u64>,
    },
    Trailers(HeaderMap),
}

enum Collect<'a> {
    Head(ResponseHead<'a>),
    Trailers(HeaderMap),
}

/// Collects one h2 or h3 response header block field by field.
pub(crate) struct BlockReader<'a> {
    collect: Collect<'a>,
    error: Option<&'static str>,
}

impl<'a> BlockReader<'a> {
    pub(crate) fn new(state: ResponseState, slab: &'a mut BytesMut) -> Self {
        let collect = match state {
            ResponseState::Initial(_) => {
                slab.clear();
                Collect::Head(ResponseHead {
                    status: None,
                    regular: false,
                    slab,
                    seen: Seen::default(),
                    length: None,
                })
            }
            ResponseState::Final | ResponseState::Trailers => Collect::Trailers(HeaderMap::new()),
        };
        Self {
            collect,
            error: None,
        }
    }

    #[inline]
    pub(crate) fn field(&mut self, name: &[u8], value: &[u8], prevalidated: bool) {
        if self.error.is_some() {
            return;
        }
        let pseudo = name.starts_with(b":");
        let result = match &mut self.collect {
            Collect::Head(head) if pseudo => head.pseudo(name, value),
            Collect::Head(head) => head.field_raw(name, value, prevalidated),
            Collect::Trailers(_) if pseudo => Err("trailers must not contain pseudo-headers"),
            Collect::Trailers(fields) => {
                if let Err(err) = validate_response_field(name, value, prevalidated) {
                    Err(err)
                } else if let (Ok(n), Ok(v)) =
                    (HeaderName::from_bytes(name), HeaderValue::from_bytes(value))
                {
                    fields
                        .try_append(n, v)
                        .map(|_| ())
                        .map_err(|_full| "response contains too many fields")
                } else {
                    Err("response contains malformed fields")
                }
            }
        };
        self.error = result.err();
    }

    pub(crate) fn finish(self, state: &mut ResponseState) -> Result<ResponseBlock, &'static str> {
        match self.collect {
            Collect::Head(head) => {
                if let Some(error) = self.error {
                    head.slab.clear();
                    return Err(error);
                }
                let Some(status) = head.status else {
                    head.slab.clear();
                    return Err("response missing :status pseudo-header");
                };
                if let Err(err) = state.head(status) {
                    head.slab.clear();
                    return Err(err);
                }
                if status.is_informational() {
                    let data = head.slab.split().freeze();
                    return Ok(ResponseBlock::Informational {
                        status,
                        headers: Fields::packed(data, head.seen),
                    });
                }
                let data = head.slab.split().freeze();
                Ok(ResponseBlock::Final {
                    status,
                    headers: Fields::packed(data, head.seen),
                    length: head.length,
                })
            }
            Collect::Trailers(fields) => {
                state.trailers()?;
                match self.error {
                    Some(error) => Err(error),
                    None => Ok(ResponseBlock::Trailers(fields)),
                }
            }
        }
    }
}

struct ResponseHead<'a> {
    status: Option<StatusCode>,
    regular: bool,
    slab: &'a mut BytesMut,
    seen: Seen,
    length: Option<u64>,
}

const H2_NAME_LUT: [bool; 256] = {
    let mut lut = [false; 256];
    let mut b = 0usize;
    while b < 256 {
        lut[b] = matches!(
            b as u8,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
                | b'0'..=b'9'
                | b'a'..=b'z'
        );
        b += 1;
    }
    lut
};

#[inline]
pub(crate) fn is_valid_h2_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= u16::MAX as usize
        && name.iter().all(|&b| H2_NAME_LUT[b as usize])
}

#[inline]
fn is_valid_h2_value_byte(b: u8) -> bool {
    b == b'\t' || (b >= 0x20 && b != 0x7f)
}

#[inline]
pub(crate) fn is_valid_h2_value(value: &[u8]) -> bool {
    if value.len() > u32::MAX as usize
        || matches!(value.first(), Some(b' ' | b'\t'))
        || matches!(value.last(), Some(b' ' | b'\t'))
    {
        return false;
    }
    let (chunks, remainder) = value.as_chunks::<8>();
    for chunk in chunks {
        if !super::fields::swar_all_vchar_or_space(chunk)
            && !chunk.iter().copied().all(is_valid_h2_value_byte)
        {
            return false;
        }
    }
    remainder.iter().copied().all(is_valid_h2_value_byte)
}

#[inline]
pub(crate) fn is_valid_h2_field_with(name_valid: bool, value: &[u8]) -> bool {
    name_valid && is_valid_h2_value(value)
}

#[inline]
pub(crate) fn is_valid_h2_field(name: &[u8], value: &[u8]) -> bool {
    is_valid_h2_field_with(is_valid_h2_name(name), value)
}

#[inline]
fn is_forbidden_h2_connection_field(name: &[u8], value: &[u8]) -> bool {
    match name.len() {
        2 => name == b"te" && value != b"trailers",
        7 => name[0] == b'u' && name == b"upgrade",
        10 => matches!(name[0], b'c' | b'k') && (name == b"connection" || name == b"keep-alive"),
        16 => name[0] == b'p' && name == b"proxy-connection",
        17 => name[0] == b't' && name == b"transfer-encoding",
        _ => false,
    }
}

#[inline]
fn validate_response_field(
    name: &[u8],
    value: &[u8],
    prevalidated: bool,
) -> Result<(), &'static str> {
    if !prevalidated && !is_valid_h2_field(name, value) {
        return Err("response contains malformed fields");
    }
    if is_forbidden_h2_connection_field(name, value) {
        return Err("response contains connection-specific fields");
    }
    Ok(())
}

impl ResponseHead<'_> {
    #[inline]
    fn pseudo(&mut self, name: &[u8], value: &[u8]) -> Result<(), &'static str> {
        if self.regular || name != b":status" || self.status.is_some() {
            return Err("response contains malformed pseudo-headers");
        }
        let code = if value == b"200" {
            StatusCode::OK
        } else {
            StatusCode::from_bytes(value)
                .map_err(|_err| "response contains malformed :status pseudo-header")?
        };
        self.status = Some(code);
        Ok(())
    }

    #[inline]
    fn field_raw(
        &mut self,
        name: &[u8],
        value: &[u8],
        prevalidated: bool,
    ) -> Result<(), &'static str> {
        self.regular = true;
        validate_response_field(name, value, prevalidated)?;
        if name.len() == 14 && name == b"content-length" {
            if self.length.is_some() {
                return Err("response has multiple content-length fields");
            }
            self.length = Some(
                crate::util::parse_decimal_u64(value)
                    .ok_or("response has invalid content-length")?,
            );
        } else {
            self.seen.note_lower(name);
        }
        pack_field(self.slab, name, value);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_head(
        fields: &[(&[u8], &[u8])],
        prevalidated: bool,
    ) -> Result<ResponseBlock, &'static str> {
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
    fn enforces_te_trailers_case_sensitively() {
        for prevalidated in [false, true] {
            let ok = read_head(
                &[
                    (b"content-type", b"text/plain"),
                    (b"etag", b"\"v1\""),
                    (b"x-request-id", b"req-1"),
                    (b"te", b"trailers"),
                ],
                prevalidated,
            );
            assert!(ok.is_ok());

            for bad in [
                &b"Trailers"[..],
                &b"trailers, deflate"[..],
                &b"gzip"[..],
                &b""[..],
            ] {
                let err = read_head(&[(b"te", bad)], prevalidated)
                    .err()
                    .expect("non-trailers te value must be rejected");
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
}

#[cfg(kani)]
#[path = "state_proofs.rs"]
mod proofs;
