use std::sync::Arc;

use crate::h2::H2Config;
use crate::h2::connection::PseudoHeaders;
use crate::header_str::HeaderStr;
use crate::pool::Pool;
use crate::pool::h1::H1Io;
use crate::tls::FingerprintConnector;

use crate::error::{Error, Kind, Result};

mod debug;
mod handshake;
mod split;
mod wire;

pub(crate) use handshake::{Handshake, http_equivalent};
use handshake::{check_subprotocol, check_upgrade_response, random_sec_ws_key};
use http::header::SEC_WEBSOCKET_PROTOCOL;
use split::{WsSink, WsStream};
use wire::{WireConfig, WsConn};

/// A WebSocket message that a connection sends or receives.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Message {
    /// A UTF-8 text message.
    Text(String),
    /// A binary message.
    Binary(Vec<u8>),
    /// A ping control frame and its payload, which the protocol limits to 125 bytes.
    Ping(Vec<u8>),
    /// A pong control frame and its payload, which echoes the ping it answers.
    Pong(Vec<u8>),
    /// A close frame with an optional status code and reason.
    Close(Option<(u16, String)>),
}

type WsIo = Box<dyn H1Io + Sync>;

/// An open WebSocket connection.
pub struct WebSocket {
    inner: WsConn<WsIo>,
    version: http::Version,
    protocol: Option<String>,
    headers: http::HeaderMap,
}

impl WebSocket {
    pub(crate) async fn connect_h1(
        connector: &FingerprintConnector,
        handshake: &Handshake<'_>,
    ) -> Result<Self> {
        let (host, port) = crate::wire::host_port(handshake.url)?;
        let sec_key = random_sec_ws_key();
        let request = handshake.headers(http::Version::HTTP_11, &sec_key)?;

        let mut stream = connector
            .connect(host, port, handshake.proxy, crate::tls::AlpnPlan::Http11)
            .await
            .map_err(Error::from)?
            .stream;

        let ((status, headers, _), leftover) =
            crate::pool::upgrade_on_stream(&mut stream, handshake.url, &request).await?;
        let pairs = crate::wire::string_pairs(&headers);
        check_upgrade_response(status, &pairs, &sec_key, handshake.extra_headers)?;

        let protocol = crate::util::header_str(&headers, SEC_WEBSOCKET_PROTOCOL).map(str::to_owned);
        let ws_stream = WsConn::new(
            Box::new(stream) as WsIo,
            leftover,
            WireConfig::from_options(handshake.options),
        );

        Ok(Self {
            inner: ws_stream,
            version: http::Version::HTTP_11,
            protocol,
            headers,
        })
    }

    pub(crate) async fn connect_h2(
        pool: &Arc<Pool>,
        connector: &FingerprintConnector,
        h2_config: &H2Config,
        handshake: &Handshake<'_>,
    ) -> Result<Option<Self>> {
        let (host, port) = crate::wire::host_port(handshake.url)?;
        let pseudo = connect_pseudo(handshake.url, host, port);
        let headers = handshake.headers(http::Version::HTTP_2, &random_sec_ws_key())?;

        let Some(stream) = crate::pool::open_extended_connect(
            pool,
            connector,
            h2_config,
            handshake.url,
            handshake.proxy,
            pseudo,
            headers,
        )
        .await?
        else {
            return Ok(None);
        };

        if stream.status() != 200 {
            return Err(Error::new(Kind::Request).with_message(format!(
                "ws handshake: h2 extended CONNECT returned :status {}",
                stream.status()
            )));
        }

        check_subprotocol(stream.response_headers(), handshake.extra_headers)?;

        let headers = header_map_from_pairs(stream.response_headers());
        let protocol = crate::util::header_str(&headers, SEC_WEBSOCKET_PROTOCOL).map(str::to_owned);

        let ws_stream = WsConn::new(
            Box::new(stream) as WsIo,
            Vec::new(),
            WireConfig::from_options(handshake.options),
        );
        Ok(Some(Self {
            inner: ws_stream,
            version: http::Version::HTTP_2,
            protocol,
            headers,
        }))
    }

    /// Sends one message.
    pub async fn send(&mut self, msg: Message) -> Result<()> {
        self.inner.send(msg).await
    }

    /// Receives the next message, or `None` once the connection has closed; a ping is returned as `Message::Ping` and answered with a pong on the next `recv` or `send`.
    pub async fn recv(&mut self) -> Result<Option<Message>> {
        self.inner.recv().await
    }

    /// Sends a close frame with no status code; send `Message::Close(Some((code, reason)))` for a custom code and reason.
    pub async fn close(&mut self) -> Result<()> {
        self.inner.close().await
    }

    /// Returns the HTTP version (`HTTP_11` or `HTTP_2`) negotiated for the WebSocket handshake.
    #[must_use]
    pub fn version(&self) -> http::Version {
        self.version
    }

    /// Returns the subprotocol the server selected from the request's `sec-websocket-protocol` header, or `None` when none was offered.
    #[must_use]
    pub fn protocol(&self) -> Option<&str> {
        self.protocol.as_deref()
    }

    /// Returns the handshake response headers.
    #[must_use]
    pub fn headers(&self) -> &http::HeaderMap {
        &self.headers
    }

    /// Returns the first handshake response header with the given name as text, or `None` when it is absent or not visible ASCII.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        crate::util::header_str(&self.headers, name)
    }

    /// Splits the connection into a message sink and a message stream.
    pub fn split(
        self,
    ) -> (
        impl futures_util::Sink<Message, Error = Error> + Send + Unpin,
        impl futures_util::Stream<Item = Result<Message>> + Send + Unpin,
    ) {
        let (sink, stream) = self.halves();
        let stream = Box::pin(futures_util::stream::unfold(
            Some(stream),
            |state| async move {
                let mut stream = state?;
                match stream.recv().await {
                    Ok(Some(msg)) => Some((Ok(msg), Some(stream))),
                    Ok(None) => None,
                    Err(e) => Some((Err(e), None)),
                }
            },
        ));
        (sink, stream)
    }

    fn halves(self) -> (WsSink, WsStream) {
        let (tx, rx) = self.inner.split();
        (
            WsSink {
                inner: tx,
                version: self.version,
            },
            WsStream {
                inner: rx,
                version: self.version,
            },
        )
    }
}

fn header_map_from_pairs(pairs: &[(String, String)]) -> http::HeaderMap {
    let mut map = http::HeaderMap::with_capacity(pairs.len());
    for (name, value) in pairs {
        if let (Ok(name), Ok(value)) = (
            http::HeaderName::from_bytes(name.as_bytes()),
            http::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            map.append(name, value);
        }
    }
    map
}

fn connect_pseudo(url: &url::Url, host: &str, port: u16) -> PseudoHeaders {
    PseudoHeaders {
        method: HeaderStr::from_static("CONNECT"),
        scheme: HeaderStr::from_static("https"),
        authority: HeaderStr::from(crate::wire::authority(url, host, port).as_ref()),
        path: HeaderStr::from(crate::util::request_target(url)),
        protocol: Some(HeaderStr::from_static("websocket")),
    }
}

#[cfg(test)]
mod tests;
