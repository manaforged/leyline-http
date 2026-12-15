# Cargo features and linking

This page lists the Cargo features, how Leyline's BoringSSL coexists with
other TLS crates, and how docs.rs builds the crate. For the build targets, see
[Supported platforms](platforms.md).

## Cargo features

The package is `leyline-http` and the library is `leyline`. The cookie jar,
system trust-store loading, streaming bodies, SSE, and `Session::robots`
(`leyline::crawl::{Robots, RobotsSource, Purpose}`) always compile.

| Feature | Default | What it changes |
| --- | --- | --- |
| `cache` | yes | Adds `SessionBuilder::cache` and `Session::clear_cache` (RFC 9111 in-memory HTTP cache). Pulls in `http-cache-semantics`. |
| `profile-toml` | yes | Adds runtime TOML parsing for `SessionBuilder::profile`, `TcpProfile::from_str`, and (together with `scrape`) `SessionBuilder::block_rules`. Pulls in `toml`. Built-in profiles, platforms, and block rules are pre-compiled to JSON at build time and work without this feature. |
| `scrape` | yes | Adds bot/WAF block detection (`Block`, `SessionBuilder::block_statuses`, `Response::block`, plus `SessionBuilder::block_rules` when `profile-toml` is also enabled), `robots.txt` (`crawl::Robots`, `crawl::Purpose`, `crawl::RobotsSource`, `Session::robots`), and JA3/JA4/JA4H/JA4T/Akamai audit (`SessionBuilder::audit`, `Response::fingerprint`, `TcpProfile::ja4t`). Off removes the per-response block check. |
| `doh` | yes | Adds DNS-over-HTTPS (`SessionBuilder::doh`) and the RFC 8484 / SVCB/ECH DNS wire codec. |
| `charset` | yes | Adds `encoding_rs`. Without it, `Response::text` decodes lossy UTF-8 and ignores the `Content-Type` charset. |
| `compression-gzip` | yes | gzip bodies and the zlib certificate decompressor. Pulls in `flate2`. |
| `compression-brotli` | yes | Brotli bodies and the Brotli certificate decompressor. Pulls in `brotli`. |
| `compression-deflate` | yes | deflate bodies and the zlib certificate decompressor. Pulls in `flate2`. |
| `compression-zstd` | yes | zstd bodies and the zstd certificate decompressor. Pulls in `zstd`. |
| `multipart` | yes | Adds `leyline::multipart` and `RequestBuilder::multipart`. |
| `websocket` | yes | Adds `RequestBuilder::websocket`, `WebSocket`, and `Message`. |
| `http3` | yes | Adds the `Http3` and `Race` policies and `leyline-quiche`. |
| `html` | yes | Implies `multipart` and `scrape`. Adds `leyline::html`, `Session::crawl` (`crawl::{Crawl, Page, Respect, Scope, SkipReason}`), and `Tab::submit_form`. See [Accounts](accounts.md#log-in-with-the-pages-form). |
| `socks` | no | SOCKS5 proxies, and HTTP/3 through a SOCKS5 proxy. Without it, a `socks5://` or `socks5h://` session proxy, proxy list entry, or environment proxy fails `build()` with `Kind::Config`, and one set on a request fails that request with `Kind::Proxy`. |
| `tower` | no | Implements `tower_service::Service` for `Session`. See [Service integration](service-integration.md#use-the-tower-adapter) for the setup. |
| `test-util` | no | Adds `leyline::testing`. Enable it in `[dev-dependencies]` only. See [Testing](testing.md). |
| `bench-internals` | no | Adds the hidden `leyline::internals` module for Leyline's own tests, benches, and fuzz targets. Outside the semver promise. |
| `full` | no | Every feature above except `test-util` and `bench-internals`. |

Each compression feature gates both the body codec and the matching RFC 8879
certificate decompressor. A browser profile lists the certificate compression
algorithms its browser offers in `cert_compression` under `[tls]`. Keep the
matching `compression-*` features on, or `build()` fails with `Kind::Config`.
Chrome 158, for example, needs `compression-brotli`. A plain session
(`Session::new()`, or a builder without `.browser(..)`) builds with
`default-features = false`.

For a minimal backend microservice (HTTP/1.1 + HTTP/2, gzip, and Tower, without
QUIC/WebSocket/HTML/charset):

```toml
[dependencies]
leyline-http = { version = "0.3", default-features = false, features = ["compression-gzip", "tower"] }
tower-service = "0.3"
```

Build with `RUSTFLAGS="--cfg leyline_unstable_bssl"`, or enable
`bench-internals`, to reach the BoringSSL `SslContextBuilder` behind
`TlsContext`. Both are outside the semver promise.

## Symbol prefixing and openssl-sys

Leyline links next to `openssl-sys` or `boring-sys` in one binary:

- BoringSSL is built with `-DBORINGSSL_PREFIX=LEYLINE`, so every C export
  is `LEYLINE_<name>`. The C++ structs behind `SSL` and `SSL_SESSION` are
  `LEYLINE_ssl_st` and `LEYLINE_ssl_session_st`, and the internal C++ code
  is in the `bssl::LEYLINE` namespace. The bindings keep the plain Rust
  names and carry a `#[link_name]` for the prefixed export.
- `leyline-bssl-sys` declares `links = "leyline_bssl"`, its own key, so it
  does not collide with a crate that claims `boringssl`.
- The build reads only `LEYLINE_BSSL_*` variables, so a value set for
  `boring-sys` never reaches Leyline.

The crates have no `fips`, `mlkem`, or `rpk` feature.

## Prebuilt BoringSSL archives

Each GitHub Release attaches prebuilt static BoringSSL archives
(`leyline-bssl-x86_64-unknown-linux-gnu.tar.gz` and
`leyline-bssl-aarch64-apple-darwin.tar.gz`, with `.sha256` checksums) so CI
jobs and Docker builds can link without compiling BoringSSL from source.
Extract the archive and point `LEYLINE_BSSL_PATH` at the directory containing
`libcrypto.a` and `libssl.a`:

```sh
mkdir -p /opt/leyline-bssl
tar -xzf leyline-bssl-x86_64-unknown-linux-gnu.tar.gz -C /opt/leyline-bssl
LEYLINE_BSSL_PATH=/opt/leyline-bssl cargo build --release
```

## Documentation build

`docs.rs` builds `leyline-http` for `x86_64-unknown-linux-gnu` only, which
keeps the build within the docs.rs limits, with `features = ["full"]`. The
docs cover every feature except `test-util` and `bench-internals`.

See [Supported platforms](platforms.md) for build targets and `LEYLINE_BSSL_*`
variables, and [MSRV](msrv.md) for the minimum Rust version.
