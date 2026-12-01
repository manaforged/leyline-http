# leyline-http

[![crates.io](https://img.shields.io/crates/v/leyline-http.svg)](https://crates.io/crates/leyline-http)
[![docs.rs](https://docs.rs/leyline-http/badge.svg)](https://docs.rs/leyline-http)
[![CI](https://github.com/manaforged/leyline-http/actions/workflows/ci.yml/badge.svg)](https://github.com/manaforged/leyline-http/actions/workflows/ci.yml)
[![MIT licensed](https://img.shields.io/crates/l/leyline-http.svg)](https://github.com/manaforged/leyline-http/blob/main/LICENSE)

Leyline is a fast async HTTP/1.1, HTTP/2, and HTTP/3 client for Rust. Sessions, cookies, proxies, crawling, resumable downloads, and browser TLS profiles all come built in.

- HTTP/1.1, HTTP/2, and HTTP/3 over BoringSSL (with a Rust TLS 1.3 record layer after handshake; see [SECURITY.md](SECURITY.md)), with a thread-per-core mode (`run_per_core`)
- Sessions with shared connections, cookies, caching, and optional blocking use
- Encrypted DNS (RFC 8484 DoH) and TLS 1.3 Encrypted Client Hello (ECH) with automatic retry recovery
- mTLS (PEM and PKCS#12), certificate pinning, Unix domain sockets, interface and local-IP binding, and rotating HTTP/HTTPS/SOCKS5 proxy pools with custom proxy headers
- Browser tabs that track referers, links, and HTML forms
- Site crawling with `robots.txt`, sitemaps, rate limits, and checkpoints
- Retries, timeouts, redirects, resumable downloads, server-sent events (SSE), and WebSocket
- Optional TLS (JA3/JA4), HTTP/2, HTTP/3, and TCP (JA4T) profiles for Chrome, Firefox, Safari, Edge, Opera, and Brave

## Example

The package is `leyline-http` and the library is `leyline`:

```toml
[dependencies]
leyline-http = "0.3"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

For a minimal backend service without HTTP/3, WebSocket, HTML, or charset decoding:

```toml
[dependencies]
leyline-http = { version = "0.3", default-features = false, features = ["compression-gzip", "tower"] }
```

```rust,no_run
use std::time::Duration;

use leyline::Session;

#[tokio::main]
async fn main() -> leyline::Result<()> {
    let session = Session::builder()
        .timeout(Duration::from_secs(15))
        .retry(2)
        .build()?;

    let body = session.get("https://example.com/").text().await?;
    println!("{body}");
    Ok(())
}
```

Rust 1.96 or later. Leyline supports every stable Rust released in the last six months; a minor release may raise the minimum to drop older ones. Building BoringSSL needs only a C and C++ compiler (no CMake, Go, Perl, Git, or libclang), and every BoringSSL symbol is prefixed so the crate links next to `openssl-sys` or `boring-sys`.

To crawl a site while respecting `robots.txt` and per-host rate limits:

```rust,no_run
use leyline::Session;

# async fn run() -> leyline::Result<()> {
let mut crawl = Session::new().crawl("https://example.com/").limit(100);
while let Some(page) = crawl.next().await {
    let page = page?;
    println!("{} ({} bytes)", page.url(), page.text().len());
}
# Ok(())
# }
```

## Performance

API-shaped traffic, measured on 2026-11-30 (UTC) at `b90abb9f` on a Ryzen 9 9950X3D: TLS 1.3 over loopback, 8 KiB or 32 KiB bodies, and six per-response headers (`x-request-id` and `etag` change on every response, `date` updates every 1,000 responses, and `cache-control`, `x-cache`, and `vary` are constant). The gateway rows also send a unique path and `x-request-id` per request and check non-empty `x-request-id` and `etag` headers on every response. Requests per second, medians of three runs of three rounds; higher is better.

| Workload | **Leyline** | h2 | hyper-util | Pingora | fasthttp | reqwest |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| HTTP/2, 8 KiB, 8 connections × 256 in flight | **205,778** | 162,298 | 162,167 | 153,659 | — | 124,632 |
| HTTP/2, 32 KiB, 8 × 256 | **133,524** | 114,645 | 113,011 | 111,601 | — | 90,602 |
| HTTP/2 gateway, 8 KiB, 8 × 256 | **176,659** | 152,784 | 140,368 | 137,821 | — | 111,877 |
| HTTP/1.1, 8 KiB, 64 parallel | **225,272** | — | 150,566 | 147,345 | 195,308 | 114,105 |
| HTTP/1.1 gateway, 8 KiB, 64 parallel | **222,948** | — | 144,424 | 130,720 | — | 108,216 |

Paired per-round ratios with 95% intervals over the three runs: Leyline is `1.26×` h2 `[1.18, 1.36]` on HTTP/2 8 KiB at `0.57×` the CPU per request, `1.19×` h2 `[1.10, 1.28]` at 32 KiB, `1.24×` h2 `[1.01, 1.52]` on the HTTP/2 gateway, `1.21×` fasthttp `[1.17, 1.25]` on HTTP/1.1, and `1.59×` hyper-util `[1.48, 1.70]` on the HTTP/1.1 gateway. At a fixed 10,000 HTTP/2 req/s with 8 KiB bodies, p99 latency is 220 µs, compared to 240 µs for h2, 283 µs for hyper-util, and 317 µs for reqwest. Receipts: `benches/comparison/results/2026-11-30-*`; reproduce with `benches/comparison/real-world.sh` and `gateway.sh`.

Over an emulated WAN link (20 ms round trip, 2 ms jitter, 0.5% packet loss each way, `tc netem` in a network namespace; same 8 KiB dynamic-header workload, three runs of three rounds), the link is the ceiling and every client lands within its noise: HTTP/2 8 × 256 gives Leyline 9,235 req/s against 9,109 for h2 and 9,145 for Pingora, and HTTP/1.1 64 parallel gives 2,760 against 2,787 for reqwest. Leyline does that work with less CPU: `0.47×` Pingora's CPU per request on HTTP/2 `[0.469, 0.474]`, `0.41×` reqwest's on HTTP/1.1 `[0.396, 0.418]`, and `0.83×` h2's at a fixed 2,000 req/s, where p99 latency ties h2 (50.4 ms against 50.3 ms, ratio `1.001 [0.948, 1.057]`). Receipts: `benches/comparison/results/2026-11-30-wan10s-*`; reproduce with `benches/comparison/wan.sh` (Linux, needs `sudo` for the namespace).

Peak client overhead, measured on 2026-11-23 with Leyline v0.3.0 on the same host: verified TLS 1.3 over loopback, identical request headers, 10-byte response bodies, medians of three runs. Tiny bodies isolate the client's per-request cost from body handling.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/bench-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/bench-light.svg">
    <img alt="Leyline HTTP/2 throughput, browser profile speed, and client CPU per request" src="docs/assets/bench-light.svg">
  </picture>
</p>

| Client | Sequential | 8 connections, 256 in flight |
| --- | ---: | ---: |
| **Leyline** | **59,009** | **1,438,580** |
| hyper-util | 46,667 | 1,124,148 |
| reqwest | 39,015 | 891,623 |
| libcurl | 48,412 | 793,204 |
| Go net/http | 42,896 | 615,231 |

At 50,000 HTTP/2 req/s, p99 latency is 115 µs (78 µs with `run_per_core`), compared to 119 µs for h2, 125 µs for libcurl, 153 µs for hyper-util, and 158 µs for reqwest. `SessionBuilder::run_per_core` runs one runtime per CPU core (sharing cookies, cache, and tokens) and reaches 921k HTTP/1.1 req/s and 28 µs open-loop HTTP/1.1 p99.

See [BENCHMARKS.md](BENCHMARKS.md) for HTTP/1.1, browser profiles, client CPU per request, confidence intervals, and reproduction commands.

## Browser profiles

A browser profile sends the TLS ClientHello, HTTP/2 and HTTP/3 settings, and
header order of a real browser build, taken from captures of that browser:

```rust,no_run
use leyline::{Browser, Session};

# async fn run() -> leyline::Result<()> {
let session = Session::builder().browser(Browser::Chrome158).build()?;
# drop(session);
# Ok(())
# }
```

Profiles send larger headers, so they cost 4% to 21% of throughput. With
profiles on, Leyline handles 1.55 times the requests per second of wreq and 5.79
times those of tls-client at 256 in flight, using 0.39× and 0.12× their client
CPU per request.

## Documentation

- [User guide](https://manaforged.github.io/leyline-http/): task-by-task guides for sessions, TLS, proxies, crawling, and throughput
- [API reference](https://docs.rs/leyline-http): rustdoc for every public type and method
- [Examples](crates/leyline/examples/): 20 runnable programs (`cargo run --example api_client`)
- [For coding agents](AGENTS.md): concise patterns and type map for coding agents
- [Upgrade guide](UPGRADE.md): 1-to-1 migration tables for breaking changes
- [Changelog](CHANGELOG.md): release notes, breaking changes, and benchmark highlights
- [Qualification](QUALIFICATION.md): what is proved, tested, and measured under failure and load
- [Security](SECURITY.md): vulnerability reporting, BoringSSL provenance, and upstream CVE tracking

Before `1.0`, breaking changes are limited to clear correctness or ergonomic fixes, and every one is mapped in [UPGRADE.md](UPGRADE.md).

## License

[MIT](LICENSE). The BoringSSL and quiche forks keep their own licenses; see [NOTICE](NOTICE).
