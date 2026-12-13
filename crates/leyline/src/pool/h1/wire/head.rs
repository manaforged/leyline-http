use super::*;
use crate::wire::BodyKind;

pub(in crate::pool::h1) fn invalid_method(method: &str) -> Error {
    Error::config(format!(
        "invalid HTTP method `{method}`: non-token bytes not allowed"
    ))
}

pub(in crate::pool::h1) fn validate<K: AsRef<str>, V: AsRef<str>>(
    method: &Method,
    headers: &[(K, V)],
) -> Result<(), Error> {
    if !is_valid_token(method.as_str()) {
        return Err(invalid_method(method.as_str()));
    }
    for (name, value) in headers {
        let (name, value) = (name.as_ref(), value.as_ref());
        if !is_valid_token(name) {
            return Err(Error::config(format!(
                "invalid header name `{name}`: non-token bytes not allowed"
            )));
        }
        if !is_valid_header_value(value) {
            return Err(Error::config(format!(
                "invalid value for header `{name}`: control characters not allowed"
            )));
        }
    }
    Ok(())
}

pub(super) fn target(
    url: &url::Url,
    target: H1Target,
) -> Result<(Cow<'_, str>, Cow<'_, str>), Error> {
    let (host, port) = crate::wire::host_port(url)?;
    let authority = crate::wire::authority(url, host, port);
    let path = crate::util::request_target(url);
    let request_target = match target {
        H1Target::OriginForm => Cow::Borrowed(path),
        H1Target::AbsoluteForm => Cow::Owned(format!("{}://{}{}", url.scheme(), authority, path)),
    };
    if !is_valid_request_target(&request_target) {
        return Err(Error::config(
            "invalid request target: control characters not allowed",
        ));
    }
    Ok((request_target, authority))
}

pub(super) enum Length {
    None,
    Static(&'static str, &'static str),
    Fixed(u64),
}

impl Length {
    fn len_bytes(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Static(name, value) => name.len() + value.len() + 4,
            Self::Fixed(_) => "Content-Length".len() + 20 + 4,
        }
    }
}

pub(super) fn frame(method: &Method, headers: &[HeaderPair], body: Body) -> (Framing, Length) {
    let has_cl = contains_header(headers, "content-length");
    let has_te = contains_header(headers, "transfer-encoding");
    let length = |n: u64| {
        if !has_cl && !has_te {
            Length::Fixed(n)
        } else {
            Length::None
        }
    };
    match body.0 {
        BodyKind::Empty => {
            let zero = crate::wire::has_body_by_default(method) && !has_cl && !has_te;
            (
                Framing::None,
                if zero {
                    Length::Static("Content-Length", "0")
                } else {
                    Length::None
                },
            )
        }
        BodyKind::Bytes(b) => {
            let length = length(b.len() as u64);
            (Framing::Buffered(b), length)
        }
        BodyKind::Stream {
            stream,
            length_hint: Some(n),
        } => (Framing::Fixed { stream }, length(n.get())),
        BodyKind::Stream {
            stream,
            length_hint: None,
        } if has_cl && !has_te => (Framing::Fixed { stream }, Length::None),
        BodyKind::Stream {
            stream,
            length_hint: None,
        } => (
            Framing::Chunked { stream },
            if !has_te {
                Length::Static("Transfer-Encoding", "chunked")
            } else {
                Length::None
            },
        ),
    }
}

pub(super) struct Head<'a> {
    pub(super) method: &'a str,
    pub(super) target: &'a str,
    pub(super) host: Option<&'a str>,
    pub(super) headers: &'a [HeaderPair],
    pub(super) lines: Option<&'a [u8]>,
    pub(super) extra: Option<&'a crate::core::headers::HeaderList>,
    pub(super) length: Length,
    pub(super) keep_alive: bool,
}

fn put_line(req: &mut bytes::BytesMut, name: &str, value: &str) {
    req.extend_from_slice(name.as_bytes());
    req.extend_from_slice(b": ");
    req.extend_from_slice(value.as_bytes());
    req.extend_from_slice(b"\r\n");
}

fn put_u64_line(req: &mut bytes::BytesMut, name: &str, mut value: u64) {
    let mut digits = [0u8; 20];
    let mut pos = digits.len();
    loop {
        pos -= 1;
        digits[pos] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    req.extend_from_slice(name.as_bytes());
    req.extend_from_slice(b": ");
    req.extend_from_slice(&digits[pos..]);
    req.extend_from_slice(b"\r\n");
}

impl Head<'_> {
    pub(super) fn encode(&self, req: &mut bytes::BytesMut) {
        let line = |(name, value): (&str, &str)| name.len() + value.len() + 4;
        let size = self.method.len()
            + self.target.len()
            + 13
            + self.host.map_or(0, |host| line(("Host", host)))
            + self.lines.map_or_else(
                || {
                    self.headers
                        .iter()
                        .map(|(name, value)| line((name.as_ref(), value.as_ref())))
                        .sum::<usize>()
                },
                <[u8]>::len,
            )
            + self.extra.map_or(0, |extra| {
                extra
                    .iter()
                    .map(|(n, v)| n.as_str().len() + v.len() + 4)
                    .sum::<usize>()
            })
            + self.length.len_bytes()
            + 26;
        req.clear();
        req.reserve(size);
        req.extend_from_slice(self.method.as_bytes());
        req.extend_from_slice(b" ");
        req.extend_from_slice(self.target.as_bytes());
        req.extend_from_slice(b" HTTP/1.1\r\n");
        if let Some(host) = self.host {
            put_line(req, "Host", host);
        }
        match self.lines {
            Some(lines) => req.extend_from_slice(lines),
            None => {
                for (name, value) in self.headers {
                    put_line(req, h1_header_name(name), value);
                }
            }
        }
        if let Some(extra) = self.extra {
            for (name, value) in extra.iter() {
                if let Ok(v) = value.to_str()
                    && crate::wire::sent_on(http::Version::HTTP_11, name.as_str(), v)
                {
                    put_line(req, h1_header_name(name.as_str()), v);
                }
            }
        }
        match self.length {
            Length::None => {}
            Length::Static(name, value) => put_line(req, name, value),
            Length::Fixed(n) => put_u64_line(req, "Content-Length", n),
        }
        if self.keep_alive {
            put_line(req, "Connection", "keep-alive");
        }
        req.extend_from_slice(b"\r\n");
    }
}
