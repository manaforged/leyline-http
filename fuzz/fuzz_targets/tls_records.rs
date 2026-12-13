#![no_main]

use std::mem::MaybeUninit;
use std::net::{TcpListener, TcpStream};
use std::sync::{Mutex, OnceLock};
use std::thread;

use leyline_bssl::asn1::Asn1Time;
use leyline_bssl::bn::BigNum;
use leyline_bssl::hash::MessageDigest;
use leyline_bssl::pkey::PKey;
use leyline_bssl::records::{
    APPLICATION_DATA, HEADER_LEN, MAX_HANDSHAKE, MAX_PLAINTEXT, Records, TAG_LEN,
    next_handshake_frame, parse_post_handshake,
};
use leyline_bssl::rsa::Rsa;
use leyline_bssl::ssl::{Ssl, SslContext, SslMethod, SslVerifyMode};
use leyline_bssl::x509::{X509, X509NameBuilder};
use libfuzzer_sys::fuzz_target;

fn loopback_records() -> (Records, Records) {
    let rsa = Rsa::generate(2048).expect("rsa");
    let key = PKey::from_rsa(rsa).expect("pkey");
    let mut name = X509NameBuilder::new().expect("name");
    name.append_entry_by_text("CN", "localhost").expect("cn");
    let name = name.build();
    let mut builder = X509::builder().expect("x509");
    builder.set_version(2).expect("version");
    builder
        .set_serial_number(&BigNum::from_u32(1).expect("bn").to_asn1_integer().expect("int"))
        .expect("serial");
    builder.set_subject_name(&name).expect("subject");
    builder.set_issuer_name(&name).expect("issuer");
    builder.set_pubkey(&key).expect("pubkey");
    builder
        .set_not_before(&Asn1Time::days_from_now(0).expect("not_before"))
        .expect("set_not_before");
    builder
        .set_not_after(&Asn1Time::days_from_now(1).expect("not_after"))
        .expect("set_not_after");
    builder.sign(&key, MessageDigest::sha256()).expect("sign");
    let cert = builder.build();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let server = thread::spawn(move || {
        let (sock, _) = listener.accept().expect("accept");
        let mut ctx = SslContext::builder(SslMethod::tls()).expect("server ctx");
        ctx.set_certificate(&cert).expect("cert");
        ctx.set_private_key(&key).expect("key");
        let ssl = Ssl::new(&ctx.build()).expect("server ssl");
        let stream = ssl.accept(sock).expect("server accept");
        Records::new(stream.ssl()).expect("server TLS 1.3 records")
    });

    let sock = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let mut ctx = SslContext::builder(SslMethod::tls()).expect("client ctx");
    ctx.set_verify(SslVerifyMode::NONE);
    let ssl = Ssl::new(&ctx.build()).expect("client ssl");
    let client_stream = ssl.connect(sock).expect("client connect");
    let client = Records::new(client_stream.ssl()).expect("client TLS 1.3 records");
    let server = server.join().expect("server thread");
    (client, server)
}

fn shared_pairs() -> &'static (Mutex<(Records, Records)>, Mutex<Records>) {
    static PAIRS: OnceLock<(Mutex<(Records, Records)>, Mutex<Records>)> = OnceLock::new();
    PAIRS.get_or_init(|| {
        let roundtrip = loopback_records();
        let (_, untrusted) = loopback_records();
        (Mutex::new(roundtrip), Mutex::new(untrusted))
    })
}

fuzz_target!(|data: &[u8]| {
    let mut hs_buf = data.to_vec();
    while let Ok(Some(msg)) = next_handshake_frame(&mut hs_buf) {
        assert!(msg.len() <= MAX_HANDSHAKE);
        let _ = parse_post_handshake(&msg);
    }
    let _ = parse_post_handshake(data);

    let (roundtrip, untrusted) = shared_pairs();

    if let Ok(mut guard) = untrusted.lock() {
        let mut copy = data.to_vec();
        let _ = guard.open(&mut copy);
        let mut out = vec![MaybeUninit::<u8>::uninit(); data.len().saturating_add(16)];
        let _ = guard.open_into(data, &mut out);
    }

    if let Some((&kind, payload)) = data.split_first() {
        let content_type = if kind == 0 { APPLICATION_DATA } else { kind };
        if let Ok(mut pair) = roundtrip.lock() {
            let (client, server) = &mut *pair;
            let mut sealed = Vec::new();
            if payload.len() <= MAX_PLAINTEXT {
                client.seal(content_type, payload, &mut sealed).expect("seal");
                assert_eq!(sealed.len(), HEADER_LEN + payload.len() + 1 + TAG_LEN);
                let mut out = vec![MaybeUninit::<u8>::uninit(); payload.len() + 1];
                let (got_kind, got_len) = server.open_into(&sealed, &mut out).expect("open_into");
                assert_eq!(got_kind, content_type);
                assert_eq!(got_len, payload.len());
            } else {
                assert!(client.seal(content_type, payload, &mut sealed).is_err());
            }
        }
    }
});
