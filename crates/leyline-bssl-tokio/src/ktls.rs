use std::io;
use std::mem::{size_of, MaybeUninit};
use std::os::fd::{AsRawFd, RawFd};
use std::pin::Pin;
use std::task::{Context, Poll};

use leyline_bssl::records::{
    cleanse, next_handshake_frame, parse_post_handshake, process_new_session_ticket, KtlsCipher,
    KtlsDirection, KtlsKeys, PostHandshakeMessage, ALERT, APPLICATION_DATA, CLOSE_NOTIFY,
    HANDSHAKE, KEY_UPDATE_REPLY, UNCLEAN_EOF_MESSAGE, USER_CANCELED,
};
use leyline_bssl::ssl::Ssl;
use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};
use tokio::net::TcpStream;

use crate::records::{failed_error, invalid, protocol};

const TCP_ULP: libc::c_int = 31;
const SOL_TLS: libc::c_int = 282;
const TLS_TX: libc::c_int = 1;
const TLS_RX: libc::c_int = 2;
const TLS_RX_EXPECT_NO_PAD: libc::c_int = 4;
const TLS_SET_RECORD_TYPE: libc::c_int = 1;
const TLS_GET_RECORD_TYPE: libc::c_int = 2;
const TLS_1_3_VERSION: u16 = 0x0304;
const TLS_CIPHER_AES_GCM_128: u16 = 51;
const TLS_CIPHER_AES_GCM_256: u16 = 52;
const TLS_CIPHER_CHACHA20_POLY1305: u16 = 54;

#[repr(C)]
struct TlsCryptoInfo {
    version: u16,
    cipher_type: u16,
}

#[repr(C)]
struct Tls12CryptoInfoAesGcm128 {
    info: TlsCryptoInfo,
    iv: [u8; 8],
    key: [u8; 16],
    salt: [u8; 4],
    rec_seq: [u8; 8],
}

#[repr(C)]
struct Tls12CryptoInfoAesGcm256 {
    info: TlsCryptoInfo,
    iv: [u8; 8],
    key: [u8; 32],
    salt: [u8; 4],
    rec_seq: [u8; 8],
}

#[repr(C)]
struct Tls12CryptoInfoChaCha20Poly1305 {
    info: TlsCryptoInfo,
    iv: [u8; 12],
    key: [u8; 32],
    rec_seq: [u8; 8],
}

impl Drop for Tls12CryptoInfoAesGcm128 {
    fn drop(&mut self) {
        cleanse(&mut self.key);
        cleanse(&mut self.iv);
        cleanse(&mut self.salt);
    }
}

impl Drop for Tls12CryptoInfoAesGcm256 {
    fn drop(&mut self) {
        cleanse(&mut self.key);
        cleanse(&mut self.iv);
        cleanse(&mut self.salt);
    }
}

impl Drop for Tls12CryptoInfoChaCha20Poly1305 {
    fn drop(&mut self) {
        cleanse(&mut self.key);
        cleanse(&mut self.iv);
    }
}

fn set_info<T>(fd: RawFd, opt: libc::c_int, info: T) -> io::Result<()> {
    // SAFETY: `info` matches the Linux UAPI `SOL_TLS` crypto-info struct for `opt` and lives across the call.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            SOL_TLS,
            opt,
            (&raw const info).cast::<libc::c_void>(),
            size_of::<T>() as libc::socklen_t,
        )
    };
    drop(info);
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn set_tls_direction(
    fd: RawFd,
    opt: libc::c_int,
    cipher: KtlsCipher,
    dir: &KtlsDirection,
) -> io::Result<()> {
    match cipher {
        KtlsCipher::Aes128Gcm => set_info(
            fd,
            opt,
            Tls12CryptoInfoAesGcm128 {
                info: TlsCryptoInfo {
                    version: TLS_1_3_VERSION,
                    cipher_type: TLS_CIPHER_AES_GCM_128,
                },
                iv: dir.iv()[4..12].try_into().expect("8-byte GCM IV"),
                key: dir.key().try_into().expect("16-byte AES-128 key"),
                salt: dir.iv()[0..4].try_into().expect("4-byte GCM salt"),
                rec_seq: dir.seq().to_be_bytes(),
            },
        ),
        KtlsCipher::Aes256Gcm => set_info(
            fd,
            opt,
            Tls12CryptoInfoAesGcm256 {
                info: TlsCryptoInfo {
                    version: TLS_1_3_VERSION,
                    cipher_type: TLS_CIPHER_AES_GCM_256,
                },
                iv: dir.iv()[4..12].try_into().expect("8-byte GCM IV"),
                key: dir.key().try_into().expect("32-byte AES-256 key"),
                salt: dir.iv()[0..4].try_into().expect("4-byte GCM salt"),
                rec_seq: dir.seq().to_be_bytes(),
            },
        ),
        KtlsCipher::ChaCha20Poly1305 => set_info(
            fd,
            opt,
            Tls12CryptoInfoChaCha20Poly1305 {
                info: TlsCryptoInfo {
                    version: TLS_1_3_VERSION,
                    cipher_type: TLS_CIPHER_CHACHA20_POLY1305,
                },
                iv: *dir.iv(),
                key: dir.key().try_into().expect("32-byte ChaCha20 key"),
                rec_seq: dir.seq().to_be_bytes(),
            },
        ),
    }
}

pub(crate) enum KtlsInstallError {
    /// Failed before `TLS_TX` was installed; the socket is untouched and safe to fall back.
    BeforeTx,
    /// `TLS_TX` is already irreversibly installed on the socket; falling back would double-encrypt.
    AfterTx(io::Error),
}

pub(crate) fn install_ktls(fd: RawFd, keys: &KtlsKeys) -> Result<(), KtlsInstallError> {
    let (read, write) = keys
        .initial_directions()
        .map_err(|_| KtlsInstallError::BeforeTx)?;
    let ulp = b"tls\0";
    // SAFETY: `ulp` is a null-terminated 4-byte ASCII ULP name for `TCP_ULP`.
    let ret = unsafe {
        libc::setsockopt(
            fd,
            libc::IPPROTO_TCP,
            TCP_ULP,
            ulp.as_ptr().cast::<libc::c_void>(),
            ulp.len() as libc::socklen_t,
        )
    };
    if ret != 0 {
        return Err(KtlsInstallError::BeforeTx);
    }
    let cipher = keys.cipher();
    set_tls_direction(fd, TLS_TX, cipher, &write).map_err(|_| KtlsInstallError::BeforeTx)?;
    set_tls_direction(fd, TLS_RX, cipher, &read).map_err(KtlsInstallError::AfterTx)?;
    let no_pad: u32 = 1;
    // SAFETY: `TLS_RX_EXPECT_NO_PAD` takes a `u32` flag; best-effort opportunistic zero-copy.
    let _ = unsafe {
        libc::setsockopt(
            fd,
            SOL_TLS,
            TLS_RX_EXPECT_NO_PAD,
            (&raw const no_pad).cast::<libc::c_void>(),
            size_of::<u32>() as libc::socklen_t,
        )
    };
    Ok(())
}

/// A TLS 1.3 TCP connection offloaded to Linux kernel TLS (`SOL_TLS`).
pub struct KtlsStream {
    stream: TcpStream,
    ssl: Ssl,
    keys: KtlsKeys,
    handshake: Vec<u8>,
    pending_alert: Option<u8>,
    pending_key_update: bool,
    eof: bool,
    failed: bool,
    closing: bool,
}

impl std::fmt::Debug for KtlsStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KtlsStream")
            .field("eof", &self.eof)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl KtlsStream {
    pub(crate) fn new(stream: TcpStream, ssl: Ssl, keys: KtlsKeys) -> Self {
        Self {
            stream,
            ssl,
            keys,
            handshake: Vec::new(),
            pending_alert: None,
            pending_key_update: false,
            eof: false,
            failed: false,
            closing: false,
        }
    }

    fn fail(&mut self, err: io::Error) -> io::Error {
        self.failed = true;
        err
    }

    /// Returns the SSL whose handshake this kTLS stream follows.
    #[must_use]
    pub fn ssl(&self) -> &Ssl {
        &self.ssl
    }

    /// Returns the underlying TCP stream.
    #[must_use]
    pub fn get_ref(&self) -> &TcpStream {
        &self.stream
    }

    fn process_handshake(&mut self, fd: RawFd) -> io::Result<()> {
        let res = self.process_handshake_inner(fd);
        if res.is_err() {
            self.failed = true;
        }
        res
    }

    fn process_handshake_inner(&mut self, fd: RawFd) -> io::Result<()> {
        while let Some(message) = next_handshake_frame(&mut self.handshake).map_err(protocol)? {
            match parse_post_handshake(&message).map_err(protocol)? {
                PostHandshakeMessage::NewSessionTicket(ticket) => {
                    process_new_session_ticket(&mut self.ssl, ticket).map_err(invalid)?;
                }
                PostHandshakeMessage::KeyUpdate { update_requested } => {
                    if !self.handshake.is_empty() {
                        return Err(protocol("TLS KeyUpdate must end at a record boundary"));
                    }
                    let next_read = self.keys.rekey_read().map_err(invalid)?;
                    set_tls_direction(fd, TLS_RX, self.keys.cipher(), &next_read)
                        .map_err(|err| protocol(format!("kTLS RX rekey failed: {err}")))?;
                    if update_requested {
                        self.pending_key_update = true;
                    }
                }
            }
        }
        Ok(())
    }

    fn poll_pending_key_update(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.pending_key_update {
            return Poll::Ready(Ok(()));
        }
        let fd = self.stream.as_raw_fd();
        loop {
            std::task::ready!(self.stream.poll_write_ready(cx))?;
            match self
                .stream
                .try_io(Interest::WRITABLE, || send_record(fd, HANDSHAKE, &KEY_UPDATE_REPLY))
            {
                Ok(()) => {
                    let next_write = match self.keys.rekey_write() {
                        Ok(dir) => dir,
                        Err(err) => return Poll::Ready(Err(self.fail(invalid(err)))),
                    };
                    if let Err(err) = set_tls_direction(fd, TLS_TX, self.keys.cipher(), &next_write)
                    {
                        return Poll::Ready(Err(
                            self.fail(protocol(format!("kTLS TX rekey failed: {err}")))
                        ));
                    }
                    self.pending_key_update = false;
                    return Poll::Ready(Ok(()));
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => {
                    return Poll::Ready(Err(
                        self.fail(protocol(format!("kTLS KeyUpdate reply failed: {err}")))
                    ));
                }
            }
        }
    }
}

fn recv_ktls(fd: RawFd, out: &mut [MaybeUninit<u8>]) -> io::Result<(usize, u8)> {
    let mut iov = libc::iovec {
        iov_base: out.as_mut_ptr().cast::<libc::c_void>(),
        iov_len: out.len(),
    };
    let mut cmsg_buf = [0u64; 8];
    // SAFETY: zeroed `msghdr` is valid before setting `msg_iov` and `msg_control`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = size_of::<[u64; 8]>() as _;
    // SAFETY: `fd` is a valid non-blocking socket; `iov` and `cmsg_buf` live for the call.
    let n = unsafe { libc::recvmsg(fd, &raw mut msg, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut record_type = APPLICATION_DATA;
    // SAFETY: `msg` was populated by `recvmsg` using `cmsg_buf`.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
    while !cmsg.is_null() {
        // SAFETY: `cmsg` is non-null and within `cmsg_buf`.
        let hdr = unsafe { &*cmsg };
        if hdr.cmsg_level == SOL_TLS && hdr.cmsg_type == TLS_GET_RECORD_TYPE {
            // SAFETY: `TLS_GET_RECORD_TYPE` carries one `u8` content type byte.
            record_type = unsafe { *libc::CMSG_DATA(cmsg) };
            break;
        }
        // SAFETY: `cmsg` is a valid pointer inside `msg`.
        cmsg = unsafe { libc::CMSG_NXTHDR(&raw const msg, cmsg) };
    }
    Ok((n as usize, record_type))
}

fn send_record(fd: RawFd, record_type: u8, payload: &[u8]) -> io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr().cast_mut().cast::<libc::c_void>(),
        iov_len: payload.len(),
    };
    let mut cmsg_buf = [0u64; 8];
    // SAFETY: zeroed `msghdr` is valid before setting `msg_iov` and `msg_control`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    // SAFETY: `CMSG_SPACE(1)` fits within the 64-byte `cmsg_buf`.
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(1) as _ };
    // SAFETY: `msg_control` is initialized and large enough for one 1-byte cmsg.
    let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
    if !cmsg.is_null() {
        // SAFETY: `cmsg` points into `cmsg_buf` with room for one `u8` payload.
        unsafe {
            (*cmsg).cmsg_level = SOL_TLS;
            (*cmsg).cmsg_type = TLS_SET_RECORD_TYPE;
            (*cmsg).cmsg_len = libc::CMSG_LEN(1) as _;
            *libc::CMSG_DATA(cmsg) = record_type;
        }
    }
    // SAFETY: `fd` is a valid socket; `iov` and `cmsg_buf` live for the call.
    let rc = unsafe { libc::sendmsg(fd, &raw const msg, libc::MSG_NOSIGNAL) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else if rc as usize != payload.len() {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short kTLS control record write",
        ))
    } else {
        Ok(())
    }
}

fn classify_recv_err(err: io::Error) -> io::Error {
    match err.raw_os_error() {
        Some(libc::EBADMSG | libc::EKEYEXPIRED | libc::EINVAL) => {
            protocol(format!("kTLS decrypt error: {err}"))
        }
        _ => err,
    }
}

impl AsyncRead for KtlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(failed_error()));
        }
        if this.pending_key_update {
            if let Poll::Ready(res) = this.poll_pending_key_update(cx) {
                res?;
            }
        }
        if this.eof || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let fd = this.stream.as_raw_fd();
        loop {
            std::task::ready!(this.stream.poll_read_ready(cx))?;
            // SAFETY: `recv_ktls` only writes initialized bytes into `unfilled_mut`.
            let res = this.stream.try_io(Interest::READABLE, || {
                let out = unsafe { buf.unfilled_mut() };
                recv_ktls(fd, out)
            });
            match res {
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => return Poll::Ready(Err(this.fail(classify_recv_err(err)))),
                Ok((0, _)) => {
                    this.failed = true;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        UNCLEAN_EOF_MESSAGE,
                    )));
                }
                Ok((n, APPLICATION_DATA)) => {
                    if this.pending_alert.is_some() {
                        return Poll::Ready(Err(this.fail(protocol(
                            "TLS application data interleaved with fragmented alert",
                        ))));
                    }
                    if !this.handshake.is_empty() {
                        return Poll::Ready(Err(this.fail(protocol(
                            "TLS application data interleaved with fragmented handshake",
                        ))));
                    }
                    this.keys.note_application_data();
                    // SAFETY: `recv_ktls` initialized the first `n` bytes of `buf.unfilled_mut()`.
                    unsafe {
                        buf.assume_init(n);
                    }
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Ok((n, HANDSHAKE)) => {
                    if this.pending_alert.is_some() {
                        return Poll::Ready(Err(this.fail(protocol(
                            "TLS handshake interleaved with fragmented alert",
                        ))));
                    }
                    // SAFETY: `recv_ktls` initialized the first `n` bytes of `buf.unfilled_mut()`.
                    let payload = unsafe {
                        let out = buf.unfilled_mut();
                        std::slice::from_raw_parts(out.as_ptr().cast::<u8>(), n)
                    };
                    this.handshake.extend_from_slice(payload);
                    this.process_handshake(fd)?;
                    if this.pending_key_update {
                        if let Poll::Ready(res) = this.poll_pending_key_update(cx) {
                            res?;
                        }
                    }
                }
                Ok((n, ALERT)) => {
                    if !this.handshake.is_empty() {
                        return Poll::Ready(Err(this.fail(protocol(
                            "TLS alert interleaved with fragmented handshake",
                        ))));
                    }
                    // SAFETY: `recv_ktls` initialized the first `n` bytes of `buf.unfilled_mut()`.
                    let payload = unsafe {
                        let out = buf.unfilled_mut();
                        std::slice::from_raw_parts(out.as_ptr().cast::<u8>(), n)
                    };
                    let pair = match (this.pending_alert.take(), payload) {
                        (None, [level, code]) => [*level, *code],
                        (None, [level]) => {
                            this.pending_alert = Some(*level);
                            continue;
                        }
                        (Some(level), [code]) => [level, *code],
                        _ => {
                            return Poll::Ready(Err(
                                this.fail(protocol("TLS alert record has the wrong length"))
                            ));
                        }
                    };
                    match pair {
                        [_, 0] => {
                            this.eof = true;
                            return Poll::Ready(Ok(()));
                        }
                        [_, USER_CANCELED] => {}
                        [_, code] => {
                            return Poll::Ready(Err(
                                this.fail(protocol(format!("TLS peer sent fatal alert {code}")))
                            ));
                        }
                    }
                }
                Ok((_, _)) => {
                    return Poll::Ready(Err(
                        this.fail(protocol("TLS record has an unknown content type"))
                    ));
                }
            }
        }
    }
}

impl AsyncWrite for KtlsStream {
    #[inline]
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(failed_error()));
        }
        std::task::ready!(this.poll_pending_key_update(cx))?;
        Pin::new(&mut this.stream).poll_write(cx, buf)
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    #[inline]
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(failed_error()));
        }
        std::task::ready!(this.poll_pending_key_update(cx))?;
        Pin::new(&mut this.stream).poll_write_vectored(cx, bufs)
    }

    #[inline]
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(failed_error()));
        }
        std::task::ready!(this.poll_pending_key_update(cx))?;
        Pin::new(&mut this.stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let mut alert_err = None;
        if !this.closing && !this.failed {
            if let Err(err) = std::task::ready!(this.poll_pending_key_update(cx)) {
                alert_err = Some(err);
                this.closing = true;
            }
        }
        if !this.closing && !this.failed {
            let fd = this.stream.as_raw_fd();
            loop {
                std::task::ready!(this.stream.poll_write_ready(cx))?;
                match this
                    .stream
                    .try_io(Interest::WRITABLE, || send_record(fd, ALERT, &CLOSE_NOTIFY))
                {
                    Ok(()) => {
                        this.closing = true;
                        break;
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(err) => {
                        this.closing = true;
                        alert_err = Some(err);
                        break;
                    }
                }
            }
        }
        let shutdown = std::task::ready!(Pin::new(&mut this.stream).poll_shutdown(cx));
        Poll::Ready(match (alert_err, shutdown) {
            (Some(err), _) => Err(err),
            (None, res) => res,
        })
    }
}
