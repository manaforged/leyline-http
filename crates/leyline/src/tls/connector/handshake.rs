use std::future::Future;

use leyline_bssl::ssl::SslVerifyMode;
use leyline_bssl::x509::X509VerifyError;
use tokio::net::TcpStream;

use super::{FingerprintConnector, TCP};
use crate::tls::AlpnPlan;
use crate::tls::alpn::HTTP11_WIRE;
use crate::tls::error::TlsError;
use crate::tls::trust::{
    TrustFailure, VerificationFailure, install_verifier, take_verification_failure,
};
use crate::tls::{TlsIo, TlsStream};
use crate::trace;

#[derive(Clone, Copy)]
pub(super) enum EchMode<'a> {
    Session,
    Override(&'a [u8]),
    Disabled,
}

pub(super) enum HandshakeFailure {
    EchRetry {
        retry_configs: Vec<u8>,
        error: TlsError,
    },
    Error(TlsError),
}

impl HandshakeFailure {
    pub(super) fn into_error(self) -> TlsError {
        match self {
            Self::EchRetry { error, .. } | Self::Error(error) => error,
        }
    }
}

impl FingerprintConnector {
    pub(crate) fn tls_handshake(
        &self,
        tcp_stream: TcpStream,
        host: &str,
        session_key: &str,
        plan: AlpnPlan,
    ) -> impl Future<Output = Result<TlsStream, TlsError>> {
        let fut =
            self.tls_handshake_with_ech(tcp_stream, host, session_key, plan, EchMode::Disabled);
        async move { fut.await.map_err(HandshakeFailure::into_error) }
    }

    pub(super) fn tls_handshake_with_ech(
        &self,
        tcp_stream: TcpStream,
        host: &str,
        session_key: &str,
        plan: AlpnPlan,
        ech_mode: EchMode<'_>,
    ) -> impl Future<Output = Result<TlsStream, HandshakeFailure>> {
        let records = self.hello.records();
        #[cfg(target_os = "linux")]
        let ktls = self.trust.ktls;
        self.handshake_over(
            tcp_stream,
            host,
            session_key,
            plan,
            ech_mode,
            move |stream| {
                #[cfg(target_os = "linux")]
                let stream = if ktls {
                    match stream.into_ktls() {
                        Ok(ktls_stream) => return Ok(TlsIo::Ktls(Box::new(ktls_stream))),
                        Err(Ok(stream)) => stream,
                        Err(Err(err)) => return Err(err),
                    }
                } else {
                    stream
                };
                if !records {
                    return Ok(TlsIo::Boring(stream));
                }
                Ok(match stream.into_records() {
                    Ok(stream) => TlsIo::Records(Box::new(stream)),
                    Err(stream) => TlsIo::Boring(stream),
                })
            },
        )
    }

    pub(super) fn tls_handshake_nested_with_ech(
        &self,
        inner: TlsIo,
        host: &str,
        session_key: &str,
        plan: AlpnPlan,
        ech_mode: EchMode<'_>,
    ) -> impl Future<Output = Result<TlsStream, HandshakeFailure>> {
        self.handshake_over(inner, host, session_key, plan, ech_mode, |stream| {
            Ok(TlsIo::Nested(Box::new(stream)))
        })
    }

    #[cfg(unix)]
    pub(super) fn tls_handshake_unix_with_ech(
        &self,
        unix_stream: tokio::net::UnixStream,
        host: &str,
        session_key: &str,
        plan: AlpnPlan,
        ech_mode: EchMode<'_>,
    ) -> impl Future<Output = Result<TlsStream, HandshakeFailure>> {
        self.handshake_over(unix_stream, host, session_key, plan, ech_mode, |stream| {
            Ok(TlsIo::Unix(Box::new(stream)))
        })
    }

    async fn handshake_over<S>(
        &self,
        io: S,
        host: &str,
        session_key: &str,
        plan: AlpnPlan,
        ech_mode: EchMode<'_>,
        wrap: impl FnOnce(leyline_bssl_tokio::SslStream<S>) -> std::io::Result<TlsIo>,
    ) -> Result<TlsStream, HandshakeFailure>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let host = crate::util::bare_host(host);
        let (ssl, verification_failure) = self
            .prepare_ssl(host, session_key, plan, ech_mode)
            .map_err(HandshakeFailure::Error)?;

        let stream = match leyline_bssl_tokio::SslStreamBuilder::new(ssl, io)
            .connect()
            .await
        {
            Ok(stream) => stream,
            Err(e) => {
                let verify_error = e.ssl().and_then(|ssl| ssl.verify_result().err());
                let retry_configs = crate::tls::ech_retry_configs(e.ssl(), e.ssl_error());
                let error = classify_handshake(verification_failure.as_ref(), verify_error, e);
                return Err(match retry_configs {
                    Some(retry_configs) => HandshakeFailure::EchRetry {
                        retry_configs,
                        error,
                    },
                    None => HandshakeFailure::Error(error),
                });
            }
        };

        let ssl = stream.ssl();
        let alpn = ssl.selected_alpn_protocol().map(<[u8]>::to_vec);
        let peer_cert_der = ssl.peer_certificate().and_then(|cert| cert.to_der().ok());
        let tls_version = Some(ssl.version_str().to_string());
        let tls_cipher = ssl.current_cipher().map(|c| c.name().to_string());
        let ech_accepted = ssl.ech_accepted();
        if trace::on() {
            let proto = alpn
                .as_deref()
                .map(|p| String::from_utf8_lossy(p).into_owned());
            trace::tls(
                host,
                tls_version.as_deref(),
                tls_cipher.as_deref(),
                proto.as_deref(),
            );
        }
        let stream = wrap(stream).map_err(|err| {
            HandshakeFailure::Error(TlsError::Handshake(format!(
                "kernel TLS offload failed after TX activation: {err}"
            )))
        })?;
        Ok(TlsStream {
            stream,
            alpn,
            peer_cert_der,
            tls_version,
            tls_cipher,
            ech_accepted,
        })
    }

    fn prepare_ssl(
        &self,
        host: &str,
        session_key: &str,
        plan: AlpnPlan,
        ech_mode: EchMode<'_>,
    ) -> Result<(leyline_bssl::ssl::Ssl, Option<VerificationFailure>), TlsError> {
        let mut config = self
            .ssl_connector
            .configure()
            .map_err(TlsError::from_stack)?;
        if self.trust.accepts_invalid_certs() || self.trust.accepts_invalid_hostnames() {
            config.set_verify_hostname(false);
        }
        if plan == AlpnPlan::Http11 {
            config
                .set_alpn_protos(HTTP11_WIRE)
                .map_err(TlsError::from_stack)?;
        }
        let mut ssl = config.into_ssl(host).map_err(TlsError::from_stack)?;
        let insecure = self.trust.accepts_invalid_certs();
        if insecure {
            ssl.set_verify(SslVerifyMode::NONE);
        }
        let verification_failure = install_verifier(&mut ssl, &self.trust, host, TCP);
        if !insecure {
            self.session_cache.attach(&mut ssl, session_key)?;
        }
        self.hello.apply(&mut ssl, plan.alps())?;
        let ech = match ech_mode {
            EchMode::Session => self.trust.ech_config(),
            EchMode::Override(bytes) => Some(bytes),
            EchMode::Disabled => None,
        };
        if let Some(ech) = ech {
            crate::tls::apply_ech(&mut ssl, ech).map_err(TlsError::from_stack)?;
        }
        ssl.shed_handshake_config();
        Ok((ssl, verification_failure))
    }
}

fn classify_handshake<S>(
    failure: Option<&VerificationFailure>,
    verify_error: Option<X509VerifyError>,
    error: leyline_bssl_tokio::HandshakeError<S>,
) -> TlsError {
    let verify_error = verify_error.filter(|error| *error != X509VerifyError::INVALID_CALL);
    match failure.and_then(take_verification_failure) {
        Some(TrustFailure::Certificate) => certificate(verify_error, &error),
        Some(TrustFailure::Hostname) => TlsError::Hostname(error.to_string()),
        Some(TrustFailure::Pinning) => TlsError::Pinning(error.to_string()),
        None if matches!(
            verify_error,
            Some(X509VerifyError::HOSTNAME_MISMATCH | X509VerifyError::IP_ADDRESS_MISMATCH)
        ) =>
        {
            TlsError::Hostname(error.to_string())
        }
        None if verify_error.is_some() => certificate(verify_error, &error),
        None => TlsError::from_handshake(&error),
    }
}

fn certificate<S>(
    verify_error: Option<X509VerifyError>,
    error: &leyline_bssl_tokio::HandshakeError<S>,
) -> TlsError {
    TlsError::Certificate {
        verify_code: verify_error.map(|e| e.as_raw()),
        reason: verify_error.map(|e| e.error_string()),
        detail: error.to_string(),
    }
}
