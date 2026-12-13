use std::ops::Range;
use std::ptr::NonNull;

use crate::error::ErrorStack;
use crate::ffi;
use crate::foreign_types::ForeignTypeRef;
use crate::ssl::SslRef;
use crate::{cvt, cvt_p};

/// The record content type of application data.
pub const APPLICATION_DATA: u8 = 23;
/// The record content type of a handshake message.
pub const HANDSHAKE: u8 = 22;
/// The record content type of an alert.
pub const ALERT: u8 = 21;
/// The largest plaintext one record carries.
pub const MAX_PLAINTEXT: usize = 16 * 1024;
/// The length of a record header.
pub const HEADER_LEN: usize = 5;
/// The largest record body a peer may send: plaintext, content type, padding, and tag.
pub const MAX_BODY: usize = MAX_PLAINTEXT + 256;
/// The error message used when a TLS peer closes the transport without `close_notify`.
pub const UNCLEAN_EOF_MESSAGE: &str = "TLS peer closed connection without close_notify";
/// The two-byte TLS `close_notify` alert payload.
pub const CLOSE_NOTIFY: [u8; 2] = [1, 0];
/// The TLS `user_canceled` alert description code.
pub const USER_CANCELED: u8 = 90;
/// The largest buffered post-handshake message accepted from a peer.
pub const MAX_HANDSHAKE: usize = 64 * 1024;
/// The five-byte TLS 1.3 `KeyUpdate(update_not_requested)` handshake message.
pub const KEY_UPDATE_REPLY: [u8; 5] = [KEY_UPDATE, 0, 0, 1, 0];

/// The AEAD authentication tag length in bytes.
pub const TAG_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const MAX_SECRET: usize = 48;
const KEY_UPDATE: u8 = 24;
const NEW_SESSION_TICKET: u8 = 4;

/// A validated TLS 1.3 post-handshake handshake message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostHandshakeMessage<'a> {
    /// A `NewSessionTicket` handshake message to feed back to BoringSSL.
    NewSessionTicket(&'a [u8]),
    /// A `KeyUpdate` handshake message, indicating whether the peer requested a reply.
    KeyUpdate {
        /// True when the peer sent `update_requested` (1).
        update_requested: bool,
    },
}

/// Pops one complete TLS handshake message frame from `buf`, enforcing `MAX_HANDSHAKE`.
pub fn next_handshake_frame(buf: &mut Vec<u8>) -> Result<Option<Vec<u8>>, &'static str> {
    if buf.len() > MAX_HANDSHAKE {
        return Err("TLS post-handshake message exceeds 64 KiB");
    }
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = usize::from(buf[1]) << 16 | usize::from(buf[2]) << 8 | usize::from(buf[3]);
    let total = 4 + len;
    if total > MAX_HANDSHAKE {
        return Err("TLS post-handshake message exceeds 64 KiB");
    }
    if buf.len() < total {
        return Ok(None);
    }
    Ok(Some(buf.drain(..total).collect()))
}

/// Parses one complete TLS 1.3 post-handshake message.
pub fn parse_post_handshake(message: &[u8]) -> Result<PostHandshakeMessage<'_>, &'static str> {
    match message.first().copied() {
        Some(NEW_SESSION_TICKET) => Ok(PostHandshakeMessage::NewSessionTicket(message)),
        Some(KEY_UPDATE) if message.len() == 5 && message[1..4] == [0, 0, 1] && message[4] <= 1 => {
            Ok(PostHandshakeMessage::KeyUpdate {
                update_requested: message[4] == 1,
            })
        }
        _ => Err("unexpected TLS post-handshake message"),
    }
}

/// TLS 1.3 cipher suite supported by record takeover and Linux kTLS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KtlsCipher {
    /// `TLS_AES_128_GCM_SHA256` (`0x1301`).
    Aes128Gcm,
    /// `TLS_AES_256_GCM_SHA384` (`0x1302`).
    Aes256Gcm,
    /// `TLS_CHACHA20_POLY1305_SHA256` (`0x1303`).
    ChaCha20Poly1305,
}

/// One direction's derived TLS 1.3 key, IV, and sequence number for kTLS offload.
pub struct KtlsDirection {
    key: Vec<u8>,
    iv: [u8; NONCE_LEN],
    seq: u64,
}

impl KtlsDirection {
    /// Returns the raw AEAD key bytes (16 or 32 bytes).
    #[must_use]
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    /// Returns the 12-byte TLS 1.3 base IV.
    #[must_use]
    pub fn iv(&self) -> &[u8; NONCE_LEN] {
        &self.iv
    }

    /// Returns the next TLS 1.3 record sequence number.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq
    }
}

impl Drop for KtlsDirection {
    fn drop(&mut self) {
        cleanse(&mut self.key);
        cleanse(&mut self.iv);
    }
}

/// Negotiated TLS 1.3 cipher suite and traffic secrets for kernel TLS offload.
pub struct KtlsKeys {
    cipher: KtlsCipher,
    suite: Suite,
    read_secret: Vec<u8>,
    write_secret: Vec<u8>,
    read_seq: u64,
    write_seq: u64,
    key_updates: u8,
}

// SAFETY: `Suite` holds pointers to static BoringSSL AEAD/MD tables.
unsafe impl Send for KtlsKeys {}
// SAFETY: `KtlsKeys` has no interior mutability.
unsafe impl Sync for KtlsKeys {}

impl Drop for KtlsKeys {
    fn drop(&mut self) {
        cleanse(&mut self.read_secret);
        cleanse(&mut self.write_secret);
    }
}

impl KtlsKeys {
    /// Extracts TLS 1.3 kTLS secrets from a finished SSL handshake with no unread buffered data.
    #[must_use]
    pub fn new(ssl: &SslRef) -> Option<Self> {
        let (suite, cipher, read_secret, write_secret, read_seq, write_seq) =
            extract_traffic_secrets(ssl)?;
        Some(Self {
            cipher,
            suite,
            read_secret,
            write_secret,
            read_seq,
            write_seq,
            key_updates: 0,
        })
    }

    /// Returns the negotiated TLS 1.3 cipher suite.
    #[must_use]
    pub fn cipher(&self) -> KtlsCipher {
        self.cipher
    }

    /// Derives the initial `(read, write)` kTLS key material on demand.
    pub fn initial_directions(&self) -> Result<(KtlsDirection, KtlsDirection), ErrorStack> {
        let (read_key, read_iv) = self.suite.expand_key_iv(&self.read_secret)?;
        let read = KtlsDirection {
            key: read_key,
            iv: read_iv,
            seq: self.read_seq,
        };
        let (write_key, write_iv) = self.suite.expand_key_iv(&self.write_secret)?;
        let write = KtlsDirection {
            key: write_key,
            iv: write_iv,
            seq: self.write_seq,
        };
        Ok((read, write))
    }

    /// Resets the consecutive `KeyUpdate` counter after receiving application data.
    pub fn note_application_data(&mut self) {
        self.key_updates = 0;
    }

    /// Advances the receive traffic secret and returns the next kTLS key/IV.
    pub fn rekey_read(&mut self) -> Result<KtlsDirection, ErrorStack> {
        if self.key_updates >= MAX_KEY_UPDATES {
            return Err(ErrorStack::internal_error_str("too many TLS key updates"));
        }
        let dir = self.suite.advance_ktls_secret(&mut self.read_secret)?;
        self.key_updates += 1;
        Ok(dir)
    }

    /// Advances the transmit traffic secret and returns the next kTLS key/IV.
    pub fn rekey_write(&mut self) -> Result<KtlsDirection, ErrorStack> {
        self.suite.advance_ktls_secret(&mut self.write_secret)
    }
}

/// Feeds a single TLS 1.3 `NewSessionTicket` handshake message back into BoringSSL.
pub fn process_new_session_ticket(ssl: &mut SslRef, message: &[u8]) -> Result<(), ErrorStack> {
    if message.first().copied() != Some(NEW_SESSION_TICKET) {
        return Err(ErrorStack::get());
    }
    // SAFETY: `ssl` is exclusively borrowed and live, and `message` covers its length.
    cvt(unsafe { ffi::SSL_process_post_handshake(ssl.as_ptr(), message.as_ptr(), message.len()) })
}

/// Queues a TLS 1.3 `KeyUpdate` handshake message on `ssl`.
pub fn request_key_update(ssl: &mut SslRef, update_requested: bool) -> Result<(), ErrorStack> {
    let flag = if update_requested {
        ffi::SSL_KEY_UPDATE_REQUESTED
    } else {
        ffi::SSL_KEY_UPDATE_NOT_REQUESTED
    };
    // SAFETY: `ssl` is exclusively borrowed and live.
    cvt(unsafe { ffi::SSL_key_update(ssl.as_ptr(), flag) })
}

struct Suite {
    cipher: KtlsCipher,
    aead: *const ffi::EVP_AEAD,
    digest: *const ffi::EVP_MD,
}

impl Suite {
    fn of(ssl: &SslRef) -> Option<Self> {
        // SAFETY: `ssl` is a live SSL whose handshake has finished, so its cipher is set.
        let id = unsafe {
            let cipher = ffi::SSL_get_current_cipher(ssl.as_ptr());
            if cipher.is_null() {
                return None;
            }
            ffi::SSL_CIPHER_get_protocol_id(cipher)
        };
        // SAFETY: the AEAD and digest getters return static tables.
        unsafe {
            match id {
                0x1301 => Some(Self {
                    cipher: KtlsCipher::Aes128Gcm,
                    aead: ffi::EVP_aead_aes_128_gcm(),
                    digest: ffi::EVP_sha256(),
                }),
                0x1302 => Some(Self {
                    cipher: KtlsCipher::Aes256Gcm,
                    aead: ffi::EVP_aead_aes_256_gcm(),
                    digest: ffi::EVP_sha384(),
                }),
                0x1303 => Some(Self {
                    cipher: KtlsCipher::ChaCha20Poly1305,
                    aead: ffi::EVP_aead_chacha20_poly1305(),
                    digest: ffi::EVP_sha256(),
                }),
                _ => None,
            }
        }
    }

    fn expand_key_iv(&self, secret: &[u8]) -> Result<(Vec<u8>, [u8; NONCE_LEN]), ErrorStack> {
        // SAFETY: the AEAD table is static.
        let key_len = unsafe { ffi::EVP_AEAD_key_length(self.aead) };
        let mut key = self.expand(secret, b"key", key_len)?;
        let mut iv = match self.expand(secret, b"iv", NONCE_LEN) {
            Ok(iv) => iv,
            Err(err) => {
                cleanse(&mut key);
                return Err(err);
            }
        };
        let mut nonce = [0; NONCE_LEN];
        nonce.copy_from_slice(&iv);
        cleanse(&mut iv);
        Ok((key, nonce))
    }

    fn expand(&self, secret: &[u8], label: &[u8], len: usize) -> Result<Vec<u8>, ErrorStack> {
        let mut info = Vec::with_capacity(10 + label.len());
        info.extend_from_slice(&u16::try_from(len).unwrap_or(u16::MAX).to_be_bytes());
        info.push(u8::try_from(6 + label.len()).unwrap_or(u8::MAX));
        info.extend_from_slice(b"tls13 ");
        info.extend_from_slice(label);
        info.push(0);
        let mut out = vec![0; len];
        // SAFETY: every pointer covers the length passed beside it.
        cvt(unsafe {
            ffi::HKDF_expand(
                out.as_mut_ptr(),
                len,
                self.digest,
                secret.as_ptr(),
                secret.len(),
                info.as_ptr(),
                info.len(),
            )
        })?;
        Ok(out)
    }

    fn next_traffic_secret(&self, secret: &[u8]) -> Result<Vec<u8>, ErrorStack> {
        self.expand(secret, b"traffic upd", secret.len())
    }

    fn advance_ktls_secret(&self, secret: &mut Vec<u8>) -> Result<KtlsDirection, ErrorStack> {
        let mut next_secret = self.next_traffic_secret(secret)?;
        let (key, iv) = match self.expand_key_iv(&next_secret) {
            Ok(pair) => pair,
            Err(err) => {
                cleanse(&mut next_secret);
                return Err(err);
            }
        };
        cleanse(secret);
        *secret = next_secret;
        Ok(KtlsDirection { key, iv, seq: 0 })
    }
}

/// Securely overwrites sensitive key material in place via `OPENSSL_cleanse`.
pub fn cleanse(buf: &mut [u8]) {
    if !buf.is_empty() {
        // SAFETY: `buf` is valid for `buf.len()` writable bytes.
        unsafe { ffi::OPENSSL_cleanse(buf.as_mut_ptr().cast(), buf.len()) }
    }
}

struct Direction {
    ctx: NonNull<ffi::EVP_AEAD_CTX>,
    iv: [u8; NONCE_LEN],
    secret: Vec<u8>,
    seq: u64,
}

// SAFETY: the AEAD context is owned by this value and only used through `&mut self`.
unsafe impl Send for Direction {}
// SAFETY: no method reads the context through `&self`.
unsafe impl Sync for Direction {}

impl Direction {
    fn new(suite: &Suite, mut secret: Vec<u8>, seq: u64) -> Result<Self, ErrorStack> {
        let (mut key, mut nonce) = match suite.expand_key_iv(&secret) {
            Ok(pair) => pair,
            Err(err) => {
                cleanse(&mut secret);
                return Err(err);
            }
        };
        // SAFETY: `key` holds `EVP_AEAD_key_length(suite.aead)` bytes.
        let ctx_res =
            cvt_p(unsafe { ffi::EVP_AEAD_CTX_new(suite.aead, key.as_ptr(), key.len(), TAG_LEN) });
        cleanse(&mut key);
        let ctx = match ctx_res {
            Ok(ctx) => ctx,
            Err(err) => {
                cleanse(&mut nonce);
                cleanse(&mut secret);
                return Err(err);
            }
        };
        let Some(ctx) = NonNull::new(ctx) else {
            cleanse(&mut nonce);
            cleanse(&mut secret);
            return Err(ErrorStack::get());
        };
        Ok(Self {
            ctx,
            iv: nonce,
            secret,
            seq,
        })
    }

    fn next(&self, suite: &Suite) -> Result<Self, ErrorStack> {
        let secret = suite.next_traffic_secret(&self.secret)?;
        Self::new(suite, secret, 0)
    }

    fn nonce(&mut self) -> Result<[u8; NONCE_LEN], ErrorStack> {
        let next_seq = self.seq.checked_add(1).ok_or_else(|| {
            ErrorStack::internal_error_str("TLS record sequence number exhausted")
        })?;
        let mut nonce = self.iv;
        for (byte, seq) in nonce[NONCE_LEN - 8..]
            .iter_mut()
            .zip(self.seq.to_be_bytes())
        {
            *byte ^= seq;
        }
        self.seq = next_seq;
        Ok(nonce)
    }
}

impl Drop for Direction {
    fn drop(&mut self) {
        cleanse(&mut self.secret);
        cleanse(&mut self.iv);
        // SAFETY: the context came from EVP_AEAD_CTX_new and is freed once.
        unsafe { ffi::EVP_AEAD_CTX_free(self.ctx.as_ptr()) }
    }
}

/// What a post-handshake message asks of the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostHandshake {
    /// Nothing more to do.
    Done,
    /// The peer asked for a KeyUpdate in return.
    UpdateRequested,
}

/// The TLS 1.3 application record protection of a connection, taken over after its handshake.
pub struct Records {
    suite: Suite,
    read: Direction,
    write: Direction,
    key_updates: u8,
}

const MAX_KEY_UPDATES: u8 = 32;

// SAFETY: `Suite` holds pointers to static tables, and `Direction` is `Send`.
unsafe impl Send for Records {}
// SAFETY: every method that touches FFI state takes `&mut self`.
unsafe impl Sync for Records {}

impl std::fmt::Debug for Records {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Records")
            .field("read_seq", &self.read.seq)
            .field("write_seq", &self.write.seq)
            .finish_non_exhaustive()
    }
}

fn extract_traffic_secrets(
    ssl: &SslRef,
) -> Option<(Suite, KtlsCipher, Vec<u8>, Vec<u8>, u64, u64)> {
    let raw = ssl.as_ptr();
    // SAFETY: `raw` is a live SSL.
    let ready = unsafe {
        ffi::SSL_version(raw) == ffi::TLS1_3_VERSION
            && ffi::SSL_in_init(raw) == 0
            && ffi::SSL_in_early_data(raw) == 0
            && ffi::SSL_has_pending(raw) == 0
    };
    if !ready {
        return None;
    }
    struct SecretBuf([u8; MAX_SECRET]);
    impl Drop for SecretBuf {
        fn drop(&mut self) {
            cleanse(&mut self.0);
        }
    }
    let suite = Suite::of(ssl)?;
    let cipher = suite.cipher;
    let mut read = SecretBuf([0; MAX_SECRET]);
    let mut write = SecretBuf([0; MAX_SECRET]);
    let mut len = 0;
    // SAFETY: both buffers hold `MAX_SECRET` bytes.
    let copied = unsafe {
        ffi::SSL_copy_traffic_secrets(
            raw,
            read.0.as_mut_ptr(),
            write.0.as_mut_ptr(),
            MAX_SECRET,
            &mut len,
        )
    };
    if copied != 1 {
        return None;
    }
    // SAFETY: `raw` is a live SSL.
    let (read_seq, write_seq) = unsafe {
        (
            ffi::SSL_get_read_sequence(raw),
            ffi::SSL_get_write_sequence(raw),
        )
    };
    Some((
        suite,
        cipher,
        read.0[..len].to_vec(),
        write.0[..len].to_vec(),
        read_seq,
        write_seq,
    ))
}

impl Records {
    /// Derives the record keys of a TLS 1.3 connection whose handshake finished and whose SSL holds no unread data.
    #[must_use]
    pub fn new(ssl: &SslRef) -> Option<Self> {
        let (suite, read, write) = Self::prepare(ssl)?;
        Some(Self {
            suite,
            read,
            write,
            key_updates: 0,
        })
    }

    fn prepare(ssl: &SslRef) -> Option<(Suite, Direction, Direction)> {
        let (suite, _, read_secret, mut write_secret, read_seq, write_seq) =
            extract_traffic_secrets(ssl)?;
        let read = match Direction::new(&suite, read_secret, read_seq) {
            Ok(read) => read,
            Err(_) => {
                cleanse(&mut write_secret);
                return None;
            }
        };
        let write = Direction::new(&suite, write_secret, write_seq).ok()?;
        Some((suite, read, write))
    }

    /// Decrypts one whole record in place and returns its content type and the plaintext range within `record`.
    pub fn open(&mut self, record: &mut [u8]) -> Result<(u8, Range<usize>), ErrorStack> {
        if record.len() < HEADER_LEN + 1 + TAG_LEN {
            return Err(ErrorStack::internal_error_str(
                "TLS record shorter than header and tag",
            ));
        }
        let (header, body) = record.split_at_mut(HEADER_LEN);
        let nonce = self.read.nonce()?;
        let mut len = 0;
        // SAFETY: the context is live; input and output are the same buffer, which BoringSSL allows.
        cvt(unsafe {
            ffi::EVP_AEAD_CTX_open(
                self.read.ctx.as_ptr(),
                body.as_mut_ptr(),
                &mut len,
                body.len(),
                nonce.as_ptr(),
                NONCE_LEN,
                body.as_ptr(),
                body.len(),
                header.as_ptr(),
                HEADER_LEN,
            )
        })?;
        let inner = body[..len]
            .iter()
            .rposition(|&b| b != 0)
            .ok_or_else(ErrorStack::get)?;
        if body[inner] == APPLICATION_DATA {
            self.key_updates = 0;
        }
        Ok((body[inner], HEADER_LEN..HEADER_LEN + inner))
    }

    /// Decrypts one whole record directly into `out` and returns its content type and plaintext length.
    pub fn open_into(
        &mut self,
        record: &[u8],
        out: &mut [std::mem::MaybeUninit<u8>],
    ) -> Result<(u8, usize), ErrorStack> {
        if record.len() < HEADER_LEN + 1 + TAG_LEN {
            return Err(ErrorStack::internal_error_str(
                "TLS record shorter than header and tag",
            ));
        }
        let (header, body) = record.split_at(HEADER_LEN);
        if out.len() < body.len() - TAG_LEN {
            return Err(ErrorStack::internal_error_str(
                "output buffer smaller than TLS record plaintext",
            ));
        }
        let nonce = self.read.nonce()?;
        let mut len = 0;
        // SAFETY: the context is live; `out` is disjoint from `record` and has at least `body.len() - TAG_LEN` writable bytes.
        cvt(unsafe {
            ffi::EVP_AEAD_CTX_open(
                self.read.ctx.as_ptr(),
                out.as_mut_ptr().cast::<u8>(),
                &mut len,
                out.len(),
                nonce.as_ptr(),
                NONCE_LEN,
                body.as_ptr(),
                body.len(),
                header.as_ptr(),
                HEADER_LEN,
            )
        })?;
        // SAFETY: `EVP_AEAD_CTX_open` initialized the first `len` bytes of `out`.
        let decrypted = unsafe { std::slice::from_raw_parts(out.as_ptr().cast::<u8>(), len) };
        let inner = decrypted
            .iter()
            .rposition(|&b| b != 0)
            .ok_or_else(ErrorStack::get)?;
        let kind = decrypted[inner];
        if kind == APPLICATION_DATA {
            self.key_updates = 0;
        }
        Ok((kind, inner))
    }

    /// Appends one record of `content_type` that carries `plaintext` (at most 16 KiB) to `out`.
    pub fn seal(
        &mut self,
        content_type: u8,
        plaintext: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), ErrorStack> {
        if plaintext.len() > MAX_PLAINTEXT {
            return Err(ErrorStack::internal_error_str(
                "TLS record plaintext exceeds 16 KiB",
            ));
        }
        let body = plaintext.len() + 1 + TAG_LEN;
        let body_len = u16::try_from(body).unwrap_or(u16::MAX);
        let nonce = self.write.nonce()?;
        let start = out.len();
        out.reserve(HEADER_LEN + body);
        let header = [
            APPLICATION_DATA,
            3,
            3,
            body_len.to_be_bytes()[0],
            body_len.to_be_bytes()[1],
        ];
        out.extend_from_slice(&header);
        let extra_in = [content_type];
        let mut out_tag_len = 0;
        let spare = out.spare_capacity_mut();
        let out_ptr = spare.as_mut_ptr().cast::<u8>();
        // SAFETY: `out.reserve(HEADER_LEN + body)` ensures `spare` has at least `body` writable
        // bytes (`plaintext.len()` for ciphertext + `1 + TAG_LEN` for encrypted content_type and
        // tag). `EVP_AEAD_CTX_seal_scatter` writes `plaintext.len()` bytes to `out_ptr` and
        // `out_tag_len` bytes (`<= 1 + TAG_LEN`) to `out_ptr.add(plaintext.len())`.
        if let Err(err) = cvt(unsafe {
            ffi::EVP_AEAD_CTX_seal_scatter(
                self.write.ctx.as_ptr(),
                out_ptr,
                out_ptr.add(plaintext.len()),
                &mut out_tag_len,
                1 + TAG_LEN,
                nonce.as_ptr(),
                NONCE_LEN,
                plaintext.as_ptr(),
                plaintext.len(),
                extra_in.as_ptr(),
                extra_in.len(),
                header.as_ptr(),
                HEADER_LEN,
            )
        }) {
            out.truncate(start);
            return Err(err);
        }
        // SAFETY: `EVP_AEAD_CTX_seal_scatter` initialized `plaintext.len() + out_tag_len` bytes.
        unsafe {
            out.set_len(start + HEADER_LEN + plaintext.len() + out_tag_len);
        }
        Ok(())
    }

    /// Applies one whole post-handshake message: a session ticket goes to the SSL, and a KeyUpdate replaces the read key.
    pub fn post_handshake(
        &mut self,
        ssl: &mut SslRef,
        message: &[u8],
    ) -> Result<PostHandshake, ErrorStack> {
        match parse_post_handshake(message) {
            Ok(PostHandshakeMessage::NewSessionTicket(ticket)) => {
                process_new_session_ticket(ssl, ticket)?;
                Ok(PostHandshake::Done)
            }
            Ok(PostHandshakeMessage::KeyUpdate { update_requested })
                if self.key_updates < MAX_KEY_UPDATES =>
            {
                self.key_updates += 1;
                self.read = self.read.next(&self.suite)?;
                Ok(if update_requested {
                    PostHandshake::UpdateRequested
                } else {
                    PostHandshake::Done
                })
            }
            _ => Err(ErrorStack::get()),
        }
    }

    /// Appends a KeyUpdate record to `out` and moves the write side to the next key.
    pub fn update_write(&mut self, out: &mut Vec<u8>) -> Result<(), ErrorStack> {
        self.seal(HANDSHAKE, &KEY_UPDATE_REPLY, out)?;
        self.write = self.write.next(&self.suite)?;
        Ok(())
    }
}
