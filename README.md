# leyline-http

[![crates.io](https://img.shields.io/crates/v/leyline-http.svg)](https://crates.io/crates/leyline-http)
[![docs.rs](https://docs.rs/leyline-http/badge.svg)](https://docs.rs/leyline-http)
[![CI](https://github.com/manaforged/leyline-http/actions/workflows/ci.yml/badge.svg)](https://github.com/manaforged/leyline-http/actions/workflows/ci.yml)
[![MIT licensed](https://img.shields.io/crates/l/leyline-http.svg)](https://github.com/manaforged/leyline-http/blob/main/LICENSE)

An extremely fast HTTP client for Rust. Sessions, crawling, and browser profiles built in.

## Quick start

Add `leyline-http` to `Cargo.toml` (the crate imports as `leyline`):

```toml
[dependencies]
leyline-http = "0.3"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

If you only need a minimal backend client (no HTTP/3, WebSocket, HTML parsing, or charset decoding):

```toml
[dependencies]
leyline-http = { version = "0.3", default-features = false, features = ["compression-gzip", "tower"] }
```

Build one `Session` and clone it across your tasks:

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

That one `Session` pools connections, tracks cookies, retries failed requests, and enforces timeouts. You can also run it in blocking mode, pin one runtime per CPU core (`run_per_core`), or opt into Linux kTLS (`Tls::ktls`).

## Three types cover the API

- **`Session`** sends requests and shares connections, cookies, cache, retries, timeouts, and proxy pools across your app.
- **`Tab`** (`session.tab()`) acts like a browser tab: it tracks the current URL (`Referer`, `Origin`, `sec-fetch-*`), follows links, and submits HTML forms.
- **`Crawl`** (`session.crawl(url)`) walks a site while respecting `robots.txt`, sitemaps, per-host rate limits, and checkpoints:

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

Leyline also supports encrypted DNS (DoH), TLS 1.3 Encrypted Client Hello (ECH), mTLS, certificate pinning, Unix domain sockets, interface binding, `103 Early Hints`, server-sent events (SSE), and WebSocket.

## Browser profiles

Turn on a browser profile to send the TLS (JA3/JA4), HTTP/2, HTTP/3, TCP (JA4T), and header order captured from Chrome, Firefox, Safari, Edge, Opera, or Brave:

```rust,no_run
use leyline::{Browser, Session};

# async fn run() -> leyline::Result<()> {
let session = Session::builder().browser(Browser::Chrome158).build()?;
# drop(session);
# Ok(())
# }
```

Browser profiles send larger headers, so they cost 4% to 21% of raw throughput. With profiles on at 256 in flight, Leyline handles 1.55× the requests per second of `wreq` and 5.79× those of `tls-client`, at 0.39× and 0.12× their client CPU per request.

## Performance

Leyline uses BoringSSL for the TLS handshake and a Rust TLS 1.3 record layer after that. Across our API-shaped benchmarks (Ryzen 9 9950X3D, verified TLS 1.3, 8 KiB and 32 KiB bodies with six per-response headers, measured 2026-12-01 at `2d6997ba`), it uses the lowest client CPU per request in every workload—20% to 39% less CPU than the runner-up (`req/s` higher is better; `µs CPU` lower is better):

| Workload | **Leyline** (`req/s` / `µs CPU`) | h2 | hyper-util | Pingora | fasthttp | reqwest |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| HTTP/2, 8 KiB, 8 × 256 | 568,473 / **10.81** | 566,193 / 16.32 | **588,112** / 18.16 | 582,906 / 16.87 | — | 514,199 / 21.34 |
| HTTP/2, 32 KiB, 8 × 256 | 337,804 / **19.79** | 339,317 / 25.51 | 343,002 / 28.90 | 353,811 / 28.17 | — | **366,468** / 29.79 |
| HTTP/2 gateway, 8 KiB, 8 × 256 | 551,916 / **12.82** | **556,568** / 17.42 | 550,437 / 18.59 | 519,711 / 18.21 | — | 457,186 / 23.19 |
| HTTP/1.1, 8 KiB, 64 parallel | 669,738 / **10.97** | — | 528,971 / 18.15 | 531,403 / 19.31 | **731,441** / 13.60 | 427,945 / 25.15 |
| HTTP/1.1 gateway, 8 KiB, 64 parallel | **684,922** / **11.59** | — | 533,701 / 19.12 | 487,583 / 21.45 | — | 398,366 / 27.84 |

At a fixed 10,000 HTTP/2 req/s (8 KiB), open-loop p99 latency is **122 µs** vs 132 µs for `h2`, 139 µs for `hyper-util`, and 157 µs for `reqwest`. Over an emulated WAN link (20 ms RTT, 0.5% packet loss each way), the link caps throughput so every client ties, while Leyline still uses 14% to 33% less client CPU.

To isolate client overhead from body size, we also benchmarked 10-byte TLS 1.3 loopback responses (v0.3.0, 2026-11-23):

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/bench-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/bench-light.svg">
  <img alt="Leyline HTTP/2 throughput, browser profile speed, and client CPU per request" src="docs/assets/bench-light.svg">
</picture>

| Client (10-byte TLS 1.3 loopback) | Sequential req/s | 8 × 256 req/s | 50k/s HTTP/2 p99 |
| --- | ---: | ---: | ---: |
| **Leyline** | **59,009** | **1,438,580** | **115 µs** (`78 µs` `run_per_core`) |
| hyper-util | 46,667 | 1,124,148 | 153 µs |
| reqwest | 39,015 | 891,623 | 158 µs |
| libcurl | 48,412 | 793,204 | 125 µs |
| Go net/http | 42,896 | 615,231 | — |

With `run_per_core`, Leyline reaches 921k HTTP/1.1 req/s and **28 µs** open-loop HTTP/1.1 p99. Full tables, 95% confidence intervals, WAN runs, and reproduction commands live in [BENCHMARKS.md](BENCHMARKS.md).

## Building and requirements

Requires Rust 1.96 or later.

BoringSSL is pinned to Chrome's stable release and checked against upstream advisories in CI ([SECURITY.md](SECURITY.md)). Building it needs a C and C++ compiler (no CMake, Go, Perl, Git, or libclang). Set `LEYLINE_BSSL_PATH` to a release archive to skip compiling it. All BoringSSL symbols are prefixed so the crate links next to `openssl-sys` or `boring-sys`.

## Documentation

- [User guide](https://manaforged.github.io/leyline-http/): task-by-task guides for sessions, TLS, proxies, crawling, and throughput
- [API reference](https://docs.rs/leyline-http): rustdoc for every public type and method
- [Examples](crates/leyline/examples/): 20 runnable programs (`cargo run --example api_client`)
- [For coding agents](AGENTS.md): concise patterns and type map for coding agents
- [Benchmarks](BENCHMARKS.md): full tables, 95% confidence intervals, WAN runs, and reproduction scripts
- [Upgrade guide](UPGRADE.md): 1-to-1 migration tables for breaking changes
- [Changelog](CHANGELOG.md): release notes, breaking changes, and benchmark highlights
- [Qualification](QUALIFICATION.md): what is proved, tested, and measured under failure and load
- [Security](SECURITY.md): vulnerability reporting, BoringSSL provenance, and upstream CVE tracking

Before `1.0`, breaking changes are limited to clear correctness or ergonomic fixes, and every one is mapped in [UPGRADE.md](UPGRADE.md).

## License

[MIT](LICENSE). Bundled BoringSSL and quiche keep their own licenses; see [NOTICE](NOTICE).
