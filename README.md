# leyline-http

[![crates.io](https://img.shields.io/crates/v/leyline-http.svg)](https://crates.io/crates/leyline-http)
[![docs.rs](https://docs.rs/leyline-http/badge.svg)](https://docs.rs/leyline-http)
[![CI](https://github.com/manaforged/leyline-http/actions/workflows/ci.yml/badge.svg)](https://github.com/manaforged/leyline-http/actions/workflows/ci.yml)
[![MIT licensed](https://img.shields.io/crates/l/leyline-http.svg)](https://github.com/manaforged/leyline-http/blob/main/LICENSE)

Leyline is a fast async HTTP/1.1, HTTP/2, and HTTP/3 client for Rust. Sessions, cookies, proxies, crawling, resumable downloads, and browser TLS profiles all come built in.

- HTTP/1.1, HTTP/2, and HTTP/3 over BoringSSL (with a Rust TLS 1.3 record layer after handshake, opt-in Linux kTLS via `Tls::ktls`, and a thread-per-core mode via `run_per_core`; see [SECURITY.md](SECURITY.md))
- Sessions with shared connections, cookies, caching, and optional blocking use
- Encrypted DNS (RFC 8484 DoH) and TLS 1.3 Encrypted Client Hello (ECH) with automatic retry recovery
- mTLS (PEM and PKCS#12), certificate pinning, Unix domain sockets, interface and local-IP binding, and rotating HTTP/HTTPS/SOCKS5 proxy pools with custom proxy headers
- Browser tabs that track referers, links, and HTML forms
- Site crawling with `robots.txt`, sitemaps, rate limits, and checkpoints
- Retries (with speculative hedging via `Retry::hedge`), timeouts, redirects, `103 Early Hints`, resumable downloads, server-sent events (SSE), and WebSocket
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

Rust 1.96 or later. Leyline supports every stable Rust released in the last six months; a minor release may raise the minimum to drop older ones. Building BoringSSL from source needs only a C and C++ compiler (no CMake, Go, Perl, Git, or libclang), or point `LEYLINE_BSSL_PATH` at a prebuilt archive from GitHub Releases to skip C++ compilation. Every BoringSSL symbol is prefixed so the crate links next to `openssl-sys` or `boring-sys`.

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

API-shaped traffic, measured on 2026-12-01 (UTC) at `2d6997ba` on a Ryzen 9 9950X3D (separate L3 CCDs for origin and client, verified TLS 1.3, uniform 30 s timeout): 8 KiB or 32 KiB bodies, and six per-response headers (`x-request-id` and `etag` change on every response, `date` updates every 1,000 responses, and `cache-control`, `x-cache`, and `vary` are constant). Gateway rows also send a unique path and `x-request-id` per request and check non-empty `x-request-id` and `etag` headers on every response. Medians of three runs of three rounds (`req/s` higher is better; `cpu_us/req` lower is better).

| Workload | **Leyline** (`req/s` / `µs CPU`) | h2 | hyper-util | Pingora | fasthttp | reqwest |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| HTTP/2, 8 KiB, 8 × 256 | 568,473 / **10.81** | 566,193 / 16.32 | **588,112** / 18.16 | 582,906 / 16.87 | — | 514,199 / 21.34 |
| HTTP/2, 32 KiB, 8 × 256 | 337,804 / **19.79** | 339,317 / 25.51 | 343,002 / 28.90 | 353,811 / 28.17 | — | **366,468** / 29.79 |
| HTTP/2 gateway, 8 KiB, 8 × 256 | 551,916 / **12.82** | **556,568** / 17.42 | 550,437 / 18.59 | 519,711 / 18.21 | — | 457,186 / 23.19 |
| HTTP/1.1, 8 KiB, 64 parallel | 669,738 / **10.97** | — | 528,971 / 18.15 | 531,403 / 19.31 | **731,441** / 13.60 | 427,945 / 25.15 |
| HTTP/1.1 gateway, 8 KiB, 64 parallel | **684,922** / **11.59** | — | 533,701 / 19.12 | 487,583 / 21.45 | — | 398,366 / 27.84 |

Paired per-round ratios with 95% intervals over the three runs: Leyline uses the **lowest client CPU per request in every cell** (`0.67×` h2 `[0.630, 0.714]` on HTTP/2 8 KiB, `0.78×` h2 `[0.763, 0.787]` at 32 KiB, `0.75×` h2 `[0.736, 0.761]` on HTTP/2 gateway, `0.80×` fasthttp `[0.749, 0.847]` on HTTP/1.1 with `48.5` vs `156.0 MiB` RSS, and `0.61×` hyper-util `[0.588, 0.640]` on HTTP/1.1 gateway). On loopback HTTP/2, the single-machine origin caps peak throughput, so Leyline ties h2 on 8 KiB (`0.984× [0.965, 1.002]`), 32 KiB (`0.967× [0.896, 1.044]`, behind reqwest `0.905× [0.839, 0.977]`), and gateway (`0.986× [0.900, 1.079]`); on HTTP/1.1 gateway Leyline leads hyper-util `1.33× [1.237, 1.428]` and ties fasthttp on HTTP/1.1 8 KiB (`0.956× [0.808, 1.132]`). At a fixed 10,000 HTTP/2 req/s (8 KiB), Leyline leads both p99 latency and CPU: **122 µs** (`18.10 µs/req`) vs 132 µs for h2 (`0.894× [0.884, 0.904]`), 139 µs for hyper-util, and 157 µs for reqwest. Receipts: `benches/comparison/results/2026-12-01-v031-*`; reproduce with `benches/comparison/real-world.sh` and `gateway.sh`.

Over an emulated WAN link (20 ms round trip, 0.5% packet loss each way, `tc netem` on a `veth` pair in a network namespace; same 8 KiB dynamic-header workload, three runs of three rounds), the link is the ceiling and every client ties within noise on throughput and p99: HTTP/2 8 × 256 gives Leyline 1,583 req/s vs 1,811 for h2 (`0.828× [0.597, 1.150]` tie) and HTTP/1.1 64 parallel gives 2,682 vs 2,753 for fasthttp (`0.938× [0.718, 1.225]` tie). Leyline uses the least CPU in all three WAN cells: `0.86×` h2 `[0.795, 0.933]` on HTTP/2 (`18.13` vs `20.56 µs/req`), `0.67×` fasthttp `[0.610, 0.737]` on HTTP/1.1 (`12.20` vs `18.45 µs/req`), and `0.85×` h2 `[0.836, 0.864]` at a fixed 2,000 req/s (`19.84` vs `23.31 µs/req`; all clients saturate at ~70% offered rate and tie on p99, `0.998× [0.933, 1.068]`). Receipts: `benches/comparison/results/2026-12-01-v031-wan-*`; reproduce with `benches/comparison/wan.sh` (Linux, needs `sudo` for the namespace).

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
