#[path = "../../harness.rs"]
mod harness;

use std::env;
use std::fs;
use std::time::Duration;

use leyline::{Browser, Protocol, Session, SessionBuilder, Timeout, Tls};

pub use harness::{WINDOW_WARM, ca, expected_body, fnv1a, window_line};

/// Configures a session from the CMP_* environment the comparison harness sets.
pub fn session_builder(ca: &[u8]) -> SessionBuilder {
    let browser = match env::var("LEYLINE_CHROME").unwrap_or_default().as_str() {
        "bare" => None,
        "" => Some(Browser::Chrome152),
        version => Some(
            format!("chrome-{version}")
                .parse::<Browser>()
                .unwrap_or_else(|_| {
                    eprintln!("leyline has no Chrome {version} profile");
                    std::process::exit(1)
                }),
        ),
    };
    let mut b = Session::builder().protocol(if h1() {
        Protocol::Http1
    } else {
        Protocol::Http2
    });
    if env::var_os("CMP_RECONNECT").is_some() {
        b = b.keep_alive(false);
    }
    if env::var_os("CMP_QUICKACK").is_some() {
        b = b.tcp_quickack(true);
    }
    if let Some(us) = env::var("CMP_BUSY_POLL_US")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        b = b.tcp_busy_poll(Duration::from_micros(us));
    }
    let ktls = env::var("CMP_KTLS").is_ok_and(|v| v == "1");
    b = b.tls(
        Tls::new()
            .system_roots(false)
            .env_roots(false)
            .ca_der(ca)
            .ktls(ktls),
    );
    if let Some(timeout) = timeout() {
        b = b.timeout(timeout);
    }
    if let Some(browser) = browser {
        b = b.browser(browser);
    }
    if let Some(n) = env::var("CMP_HOST_CONNS").ok().and_then(|v| v.parse().ok()) {
        b = b.max_connections_per_host(n);
    }
    if let Some(path) = env::var_os("CMP_HEADERS") {
        let headers = fs::read_to_string(path).expect("read request headers");
        b = b.headers(
            headers
                .lines()
                .map(|line| line.split_once('\t').expect("header name and value")),
        );
    }
    if let Ok(p) = std::env::var("PROXY")
        && !p.is_empty()
    {
        b = b.proxy(p);
    }
    b
}

fn timeout() -> Option<Timeout> {
    match env::var("CMP_TIMEOUT").as_deref() {
        Err(_) | Ok("default") => None,
        Ok("none") => Some(Timeout::new().total(None)),
        Ok(v) => Some(
            Timeout::new().total(
                v.strip_suffix('s')
                    .and_then(|n| n.parse().ok())
                    .filter(|&n: &u64| n > 0)
                    .map(Duration::from_secs)
                    .unwrap_or_else(|| {
                        panic!("CMP_TIMEOUT must be default, none or <N>s, got {v}")
                    }),
            ),
        ),
    }
}

/// Returns whether the harness asked for HTTP/1.1.
pub fn h1() -> bool {
    static H1: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| match env::var("CMP_PROTO").as_deref() {
            Ok("h1") => true,
            Ok("h2") | Err(_) => false,
            Ok(other) => panic!("CMP_PROTO must be h1 or h2, got {other}"),
        });
    *H1
}

/// Returns the HTTP version every response must use.
pub fn version() -> leyline::http::Version {
    if h1() {
        leyline::http::Version::HTTP_11
    } else {
        leyline::http::Version::HTTP_2
    }
}
