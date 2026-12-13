use leyline_quiche as quiche;

use crate::net::Resolver;
use crate::tls::FingerprintConnector;
use crate::tls::HelloOptions;
use crate::tls::builder::Transport;
use crate::tls::builder::apply_tls_with_trust;
use crate::tls::trust::Tls;

use crate::quic::H3Config;
use crate::quic::error::QuicError;
use crate::quic::transport::DatagramTransport;
use crate::quic::wire;

const DGRAM_QUEUE_LEN: usize = 16;

pub(crate) const UDP_RECV_BUFFER: usize = 65_535;

pub(crate) struct EstablishedH3 {
    pub(crate) socket: DatagramTransport,
    pub(crate) conn: Box<quiche::Connection>,
    pub(crate) h3: quiche::h3::Connection,
    pub(crate) peer_addr: std::net::SocketAddr,
    pub(crate) local_addr: std::net::SocketAddr,
    pub(crate) max_udp_payload: usize,
    pub(crate) priority_update: bool,
    pub(crate) tls: crate::wire::TlsInfo,
}

impl H3Config {
    fn build_quic_config(&self, trust: &Tls, host: &str) -> Result<quiche::Config, QuicError> {
        let mut ssl_builder =
            leyline_bssl::ssl::SslContextBuilder::new(leyline_bssl::ssl::SslMethod::tls())
                .map_err(|e| QuicError::Config(format!("quic ssl ctx: {e}")))?;
        apply_tls_with_trust(&mut ssl_builder, &self.tls, Transport::Quic, trust)
            .map_err(|e| QuicError::Config(format!("quic ssl ctx: {e}")))?;
        crate::tls::install_verifier_ctx(&mut ssl_builder, trust, Some(host), Transport::Quic);

        let mut config =
            quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, ssl_builder)
                .map_err(|e| QuicError::Config(format!("quic config: {e}")))?;
        config.verify_peer(!trust.accepts_invalid_certs());
        config
            .set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
            .map_err(|e| QuicError::Config(format!("quic alpn: {e}")))?;
        let h3 = &self.h3;
        config.set_max_idle_timeout(
            std::time::Duration::from_secs(h3.max_idle_timeout_secs).as_millis() as u64,
        );
        config.set_max_recv_udp_payload_size(usize::from(h3.max_udp_payload_size));
        config.set_max_send_udp_payload_size(usize::from(h3.max_udp_payload_size));
        config.set_initial_max_data(h3.initial_max_data);
        config.set_initial_max_stream_data_bidi_local(h3.initial_max_stream_data_bidi_local);
        config.set_initial_max_stream_data_bidi_remote(h3.initial_max_stream_data_bidi_remote);
        config.set_initial_max_stream_data_uni(h3.initial_max_stream_data_uni);
        config.set_initial_max_streams_bidi(h3.initial_max_streams_bidi);
        config.set_initial_max_streams_uni(h3.initial_max_streams_uni);
        config.set_active_connection_id_limit(h3.active_connection_id_limit);
        config.set_disable_active_migration(true);
        if let Some(ms) = h3.max_ack_delay_ms {
            config.set_max_ack_delay(ms);
        }
        if wire::sends_datagrams(h3) {
            config.enable_dgram(true, DGRAM_QUEUE_LEN, DGRAM_QUEUE_LEN);
        }
        if let Some(plan) = wire::transport_plan(h3)? {
            config.set_transport_params_plan(plan);
        }
        config.set_compatible_versions(&wire::compatible_versions(h3));
        config.set_initial_crypto_split(wire::crypto_split(h3));
        if let Some(size) = h3.initial_datagram_size {
            config.set_initial_datagram_size(usize::from(size));
        }
        if h3.settings.is_some() {
            config.grease(false);
        }
        Ok(config)
    }

    fn build_h3_config(&self) -> Result<quiche::h3::Config, QuicError> {
        let h3 = &self.h3;
        let mut h3_config =
            quiche::h3::Config::new().map_err(|e| QuicError::Config(format!("h3 config: {e}")))?;
        h3_config.set_field_section_limit(h3.header_list_limit());
        match &h3.settings {
            Some(settings) => {
                h3_config.set_settings_plan(wire::settings_plan(settings));
                h3_config
                    .set_control_frames(wire::control_frames(h3.control_grease_frame.as_ref()));
            }
            None => {
                h3_config.set_qpack_max_table_capacity(h3.qpack_max_table_capacity.unwrap_or(0));
                h3_config.set_qpack_blocked_streams(h3.qpack_blocked_streams.unwrap_or(0));
                if let Some(size) = h3.max_field_section_size {
                    h3_config.set_max_field_section_size(size);
                }
            }
        }
        Ok(h3_config)
    }
}

struct Opening {
    socket: DatagramTransport,
    conn: Box<quiche::Connection>,
    peer_addr: std::net::SocketAddr,
    local_addr: std::net::SocketAddr,
}

pub(crate) async fn connect_and_handshake(
    h3_cfg: &H3Config,
    trust: &Tls,
    connector: &FingerprintConnector,
    host: &str,
    port: u16,
    proxy: Option<&crate::net::ProxyUrl>,
) -> Result<EstablishedH3, QuicError> {
    let host = crate::util::bare_host(host);
    let mut ech_override = connector.resolve_initial_ech(host, port).await;
    let mut retried_ech = false;
    let (opening, h3) = loop {
        let ech = ech_override.as_deref().or_else(|| trust.ech_config());
        let mut opening = open(h3_cfg, trust, connector, host, port, proxy, ech).await?;
        match handshake(h3_cfg, &mut opening).await {
            Ok(h3) => break (opening, h3),
            Err((err, retry_configs)) => {
                if let Some(next) = FingerprintConnector::ech_retry_override(
                    &mut retried_ech,
                    ech.is_some(),
                    retry_configs.as_deref(),
                ) {
                    ech_override = Some(next);
                    continue;
                }
                return Err(err);
            }
        }
    };
    let Opening {
        socket,
        mut conn,
        peer_addr,
        local_addr,
    } = opening;
    let ech_accepted = conn.ssl_mut().ech_accepted();
    let tls = crate::wire::TlsInfo::from(crate::wire::TlsFacts {
        peer_cert_der: conn.peer_cert().map(Into::into),
        version: Some("TLSv1.3".into()),
        cipher: conn.cipher().map(Into::into),
        ech_accepted,
        remote_addr: Some(peer_addr),
    });
    Ok(EstablishedH3 {
        socket,
        conn,
        h3,
        peer_addr,
        local_addr,
        max_udp_payload: usize::from(h3_cfg.h3.max_udp_payload_size),
        priority_update: h3_cfg.h3.priority_update,
        tls,
    })
}

fn connection_ids(h3_cfg: &H3Config) -> Result<(Vec<u8>, Vec<u8>), QuicError> {
    let dcid_len = wire::connection_id_len(&h3_cfg.h3.dcid_length);
    validate_connection_id_len(dcid_len)?;
    let scid_len = h3_cfg.h3.scid_length.unwrap_or(dcid_len);
    if scid_len > quiche::MAX_CONN_ID_LEN {
        return Err(QuicError::Config(format!(
            "h3: scid_length must be 0..={} bytes, got {scid_len}",
            quiche::MAX_CONN_ID_LEN
        )));
    }
    Ok((
        crate::util::random_bytes(scid_len),
        crate::util::random_bytes(dcid_len),
    ))
}

async fn open(
    h3_cfg: &H3Config,
    trust: &Tls,
    connector: &FingerprintConnector,
    host: &str,
    port: u16,
    proxy: Option<&crate::net::ProxyUrl>,
    ech: Option<&[u8]>,
) -> Result<Opening, QuicError> {
    let (scid_bytes, dcid_bytes) = connection_ids(h3_cfg)?;
    let mut config = h3_cfg.build_quic_config(trust, host)?;
    let hello = HelloOptions::from_tls(&h3_cfg.tls)
        .map_err(|e| QuicError::Config(format!("quic hello: {e}")))?;
    let (socket, peer_addr) = DatagramTransport::open(connector, host, port, proxy).await?;
    let local_addr = socket
        .local_addr()
        .map_err(|e| QuicError::Socket(format!("local addr: {e}")))?;
    let scid = quiche::ConnectionId::from_ref(&scid_bytes);
    let dcid = quiche::ConnectionId::from_ref(&dcid_bytes);
    let server_name = host.parse::<std::net::IpAddr>().is_err().then_some(host);
    let mut conn = Box::new(
        quiche::connect_with_dcid(
            server_name,
            &scid,
            &dcid,
            local_addr,
            peer_addr,
            &mut config,
        )
        .map_err(|e| QuicError::Protocol(format!("quic connect: {e}")))?,
    );
    hello
        .apply(conn.ssl_mut(), true)
        .map_err(|e| QuicError::Config(format!("quic hello: {e}")))?;
    if let Some(ech) = ech {
        crate::tls::apply_ech(conn.ssl_mut(), ech)
            .map_err(|e| QuicError::Config(format!("quic ech: {e}")))?;
    }
    Ok(Opening {
        socket,
        conn,
        peer_addr,
        local_addr,
    })
}

async fn handshake(
    h3_cfg: &H3Config,
    opening: &mut Opening,
) -> Result<quiche::h3::Connection, (QuicError, Option<Vec<u8>>)> {
    let h3_config = h3_cfg.build_h3_config().map_err(|e| (e, None))?;
    let Opening {
        socket,
        conn,
        peer_addr,
        local_addr,
    } = opening;
    let mut egress = EgressBatch::new(usize::from(h3_cfg.h3.max_udp_payload_size));
    let mut buf = vec![0u8; UDP_RECV_BUFFER];
    let mut iter = 0u32;
    loop {
        iter += 1;
        if iter > 10_000 {
            return Err((
                QuicError::Protocol(format!(
                    "h3 handshake: CPU-spin guard tripped at {iter} iters: closed={} established={} h3=false",
                    conn.is_closed(),
                    conn.is_established(),
                )),
                None,
            ));
        }
        flush_egress(socket, conn, &mut egress)
            .await
            .map_err(|e| (e, None))?;
        if conn.is_closed() {
            let detail = close_reason("h3 handshake", iter, conn);
            let err = if is_crypto_close(conn) {
                QuicError::Tls(detail)
            } else {
                QuicError::Protocol(detail)
            };
            return Err((err, None));
        }
        if conn.is_established() {
            let h3 = quiche::h3::Connection::with_transport(conn, &h3_config)
                .map_err(|e| (QuicError::Protocol(format!("h3 with_transport: {e}")), None))?;
            flush_egress(socket, conn, &mut egress)
                .await
                .map_err(|e| (e, None))?;
            return Ok(h3);
        }
        let timeout = conn.timeout().unwrap_or(super::TIMER_FALLBACK);
        match tokio::time::timeout(timeout, socket.recv(&mut buf)).await {
            Ok(Ok(len)) => {
                let recv_info = quiche::RecvInfo {
                    from: *peer_addr,
                    to: *local_addr,
                };
                match conn.recv(&mut buf[..len], recv_info) {
                    Ok(_) => {}
                    Err(quiche::Error::TlsFail) => {
                        let stack = leyline_bssl::error::ErrorStack::get();
                        let retry_configs =
                            crate::tls::ech_retry_configs(Some(conn.ssl_mut()), Some(&stack));
                        return Err((QuicError::Tls(format!("quic tls: {stack}")), retry_configs));
                    }
                    Err(e) => return Err((QuicError::Protocol(format!("quic recv: {e}")), None)),
                }
            }
            Ok(Err(e)) => return Err((QuicError::Socket(format!("udp recv: {e}")), None)),
            Err(_) => conn.on_timeout(),
        }
    }
}

const EGRESS_BUFFER_CAP: usize = 64 * 1024;

pub(crate) struct EgressBatch {
    buf: Vec<u8>,
    lens: Vec<usize>,
    slot_len: usize,
    max_packets: usize,
    #[cfg(target_os = "linux")]
    gso_enabled: bool,
}

impl EgressBatch {
    pub(crate) fn new(max_udp_payload: usize) -> Self {
        let slot_len = max_udp_payload.max(1);
        let max_packets = (EGRESS_BUFFER_CAP / slot_len).clamp(1, crate::net::MAX_UDP_BATCH);
        Self {
            buf: vec![0u8; slot_len * max_packets],
            lens: Vec::with_capacity(max_packets),
            slot_len,
            max_packets,
            #[cfg(target_os = "linux")]
            gso_enabled: true,
        }
    }
}

fn udp_send_err(err: std::io::Error) -> QuicError {
    QuicError::Socket(format!("udp send: {err}"))
}

fn send_next(conn: &mut quiche::Connection, out: &mut [u8]) -> Result<Option<usize>, QuicError> {
    match conn.send(out) {
        Ok((n, _send_info)) => Ok(Some(n)),
        Err(quiche::Error::Done) => Ok(None),
        Err(quiche::Error::TlsFail) => {
            let stack = leyline_bssl::error::ErrorStack::get();
            Err(QuicError::Tls(format!("quic tls: {stack}")))
        }
        Err(e) => Err(QuicError::Protocol(format!("quic send: {e}"))),
    }
}

pub(crate) async fn flush_egress(
    socket: &DatagramTransport,
    conn: &mut quiche::Connection,
    batch: &mut EgressBatch,
) -> Result<(), QuicError> {
    if !socket.supports_direct_batch() {
        while let Some(n) = send_next(conn, &mut batch.buf[..batch.slot_len])? {
            socket.send(&batch.buf[..n]).await.map_err(udp_send_err)?;
        }
        return Ok(());
    }
    loop {
        batch.lens.clear();
        let mut used = 0usize;
        let mut done = false;
        while batch.lens.len() < batch.max_packets && used + batch.slot_len <= batch.buf.len() {
            match send_next(conn, &mut batch.buf[used..used + batch.slot_len])? {
                Some(n) => {
                    batch.lens.push(n);
                    used += n;
                }
                None => {
                    done = true;
                    break;
                }
            }
        }
        if batch.lens.is_empty() {
            return Ok(());
        }
        send_direct_batch(socket, batch).await?;
        if done {
            return Ok(());
        }
    }
}

#[cfg(target_os = "linux")]
fn gso_prefix(lens: &[usize]) -> Option<(usize, usize, u16)> {
    const MAX_GSO_PAYLOAD: usize = 65_507;
    let first = *lens.first()?;
    let seg_size = u16::try_from(first).ok()?;
    if first == 0 || lens.len() < 2 {
        return None;
    }
    let mut count = 1usize;
    let mut bytes = first;
    for &len in &lens[1..] {
        if len == 0 || len > first || bytes + len > MAX_GSO_PAYLOAD {
            break;
        }
        count += 1;
        bytes += len;
        if len < first {
            break;
        }
    }
    (count >= 2).then_some((count, bytes, seg_size))
}

#[cfg(target_os = "linux")]
fn gso_unsupported(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EIO | libc::EINVAL | libc::ENOPROTOOPT | libc::EOPNOTSUPP | libc::EMSGSIZE)
    )
}

#[cfg(target_os = "linux")]
async fn send_direct_batch(
    socket: &DatagramTransport,
    batch: &mut EgressBatch,
) -> Result<(), QuicError> {
    let mut sent = 0usize;
    let mut byte_off = 0usize;
    while sent < batch.lens.len() {
        let rem = &batch.lens[sent..];
        if batch.gso_enabled
            && let Some((count, bytes, seg_size)) = gso_prefix(rem)
        {
            match socket.try_send_gso(&batch.buf[byte_off..byte_off + bytes], seg_size) {
                Ok(_) => {
                    sent += count;
                    byte_off += bytes;
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    socket.writable().await.map_err(udp_send_err)?;
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if gso_unsupported(&e) => {
                    batch.gso_enabled = false;
                }
                Err(e) => return Err(udp_send_err(e)),
            }
        }
        let res = if rem.len() == 1 {
            socket
                .try_send(&batch.buf[byte_off..byte_off + rem[0]])
                .map(|_| 1)
        } else {
            socket.try_send_batch(&batch.buf[byte_off..], rem)
        };
        match res {
            Ok(n) => {
                byte_off += rem[..n].iter().sum::<usize>();
                sent += n;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                socket.writable().await.map_err(udp_send_err)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(udp_send_err(e)),
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn send_direct_batch(
    socket: &DatagramTransport,
    batch: &mut EgressBatch,
) -> Result<(), QuicError> {
    let mut offset = 0usize;
    for &len in &batch.lens {
        let pkt = &batch.buf[offset..offset + len];
        offset += len;
        loop {
            match socket.try_send(pkt) {
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    socket.send(pkt).await.map_err(udp_send_err)?;
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(udp_send_err(e)),
            }
        }
    }
    Ok(())
}

pub(crate) fn close_reason(ctx: &str, iter: u32, conn: &quiche::Connection) -> String {
    let peer_err = conn.peer_error().map(|e| {
        format!(
            "code={} reason={:?}",
            e.error_code,
            String::from_utf8_lossy(&e.reason)
        )
    });
    let local_err = conn.local_error().map(|e| {
        format!(
            "code={} reason={:?}",
            e.error_code,
            String::from_utf8_lossy(&e.reason)
        )
    });
    format!(
        "{ctx}: conn closed (iter={iter} established={}) peer_err={peer_err:?} local_err={local_err:?}",
        conn.is_established()
    )
}

pub(crate) fn is_crypto_close(conn: &quiche::Connection) -> bool {
    conn.peer_error()
        .or_else(|| conn.local_error())
        .is_some_and(|e| !e.is_app && (0x0100..=0x01ff).contains(&e.error_code))
}

pub(super) async fn resolve_peer(
    resolver: &dyn Resolver,
    host: &str,
    port: u16,
) -> Result<std::net::SocketAddr, QuicError> {
    let addrs = resolver
        .resolve(host, port)
        .await
        .map_err(|e| QuicError::from_net_dns(crate::net::NetError::from_dns(e)))?;
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
        .ok_or_else(|| QuicError::Dns("no address resolved".to_string()))
}

fn validate_connection_id_len(len: usize) -> Result<(), QuicError> {
    if len == 0 || len > quiche::MAX_CONN_ID_LEN {
        return Err(QuicError::Config(format!(
            "h3: dcid_length must be 1..={} bytes, got {len}",
            quiche::MAX_CONN_ID_LEN
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests;
