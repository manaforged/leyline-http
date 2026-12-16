# Changelog

The minimum supported Rust version is 1.96, two releases behind stable at
release time.

Before `1.0`, breaking changes are limited to clear correctness or ergonomic
fixes and are mapped 1-to-1 in [UPGRADE.md](UPGRADE.md) (see
[AGENTS.md](AGENTS.md) for the coding-agent reference). The BoringSSL crates
`leyline-bssl`, `leyline-bssl-sys`, and `leyline-bssl-tokio` share this version
and publish as separate crates.

## 0.3.2 - 2026-12-16

Leyline 0.3.2 trims the dependency tree (replacing `tokio-tungstenite`, `futures-util`, parallel RustCrypto crates, and runtime TOML loading of bundled profiles), adds four opt-out default Cargo features (`cache`, `profile-toml`, `scrape`, `doh`), loads bundled browser profiles lazily per variant, updates browser profiles through Chrome 159 / Edge 159 / Opera 142 / Brave 159 / Firefox 162 and BoringSSL `7968531`, and hardens split WebSocket and HTTP/2 extended `CONNECT` cancellation and shutdown.

### Added

- An Opera 142 brand profile, `Browser::Opera142`, mapped onto Chromium 159.
- A Chrome 159 profile, `Browser::Chrome159` (and lockstep `Browser::Edge159`),
  from captures of Chrome 159.0.8154.59 (macOS and Windows) and 159.0.8154.58
  (Linux).
- A Firefox 162 profile, `Browser::Firefox162`, from captures of Firefox 162.0
  on macOS, Linux, and Windows (adds HTTP/3 `PRIORITY_UPDATE`).
- A Brave (Chromium 159) profile, `Browser::Brave159`, from captures of Brave
  1.101.63 (Chromium 159) on macOS, Linux, and Windows.
- Default-on Cargo feature flags `cache`, `profile-toml`, `scrape`, and `doh`
  so `default-features = false` builds can opt out of the HTTP cache, runtime
  TOML parsing, scraping/audit helpers, and DNS-over-HTTPS. See
  [UPGRADE.md](UPGRADE.md#upgrading-from-031-to-032).

### Changed

- BoringSSL is pinned to `7968531`, the `boringssl_revision` in Chromium's DEPS
  at tag `159.0.8154.59`, and carries 7 patches.
- Replaced `tokio-tungstenite`, `futures-util`, parallel RustCrypto crates,
  and runtime TOML loading of bundled profiles with an internal RFC 6455
  WebSocket client codec, `leyline-bssl` hashing/RNG, and build-time JSON
  profile compilation, reducing normal dependencies across default and
  `--no-default-features` builds.
- Bundled browser profiles now load lazily per `Browser` variant on first
  lookup instead of parsing every bundled profile upfront.

### Fixed

- Hardened split WebSocket and HTTP/2 extended `CONNECT` lifecycles with a
  shared 2-slot `WakerFanout` across receive and write halves, terminal stream
  error propagation to both halves, transport shutdown error propagation on
  direct `close()`, RFC 6455 Pong replies during local closing (suppressed once
  transport shutdown begins), and buffered-transport reply flushing.
- Updated `Cargo.lock` to clear yanked `pin-project-lite`/`serde` versions and
  `serde_json` advisories (`RUSTSEC-2026-0650`, `RUSTSEC-2026-0659`).

### Deprecated

- `SessionBuilder::websocket_accept_unmasked_frames` is deprecated; clients
  always receive unmasked server frames per RFC 6455 §5.1.

## 0.3.1 - 2026-12-05

Leyline 0.3.1 rewrites the HTTP/1.1, HTTP/2, HPACK, and TLS 1.3 hot paths (lowest client CPU per request across all 9 verified-TLS loopback, gateway, and emulated WAN suites, 685k HTTP/1.1 gateway req/s, and 122 µs open-loop HTTP/2 p99), adds Linux kernel TLS (`Tls::ktls`), `103 Early Hints`, hedged retries, low-latency socket options, and `TCP_INFO` telemetry, updates browser profiles through Firefox 161 and Opera 141, and ships prebuilt BoringSSL archives with zero-git source builds.

### Added

- An Opera 141 brand profile, `Browser::Opera141`, mapped onto Chromium 158.
- A Firefox 161 profile, `Browser::Firefox161`, from captures of Firefox 161.0
  on macOS, Linux, and Windows.
- `SessionBuilder::tcp_quickack` (`TCP_QUICKACK`, re-armed once per drained
  read batch on persistent Linux TCP/TLS streams) and
  `SessionBuilder::tcp_busy_poll` (`SO_BUSY_POLL`) low-latency socket options
  on Linux, honoring `strict_socket_options` on unsupported platforms.
- `SessionBuilder::run_per_core_with(workers, work)` to cap the per-core worker
  count explicitly in containerized deployments.
- `SessionBuilder::outlier_ejection(failures, base, max)` to tune Happy Eyeballs
  per-IP outlier ejection thresholds and backoff caps.
- `Retry::hedge(delay)` for speculative backup requests on idempotent
  buffered requests, honoring `any_method` and `Retry::budget`.
- `Tls::ktls(bool)` for opt-in Linux kernel TLS (`SOL_TLS`) offload from
  BoringSSL TLS 1.3 traffic keys, with pre-TX fallback, post-TX error
  protection, and TLS 1.3 `KeyUpdate` handling.
- `RequestBuilder::early_hints` to handle `103 Early Hints` responses across
  HTTP/1.1, HTTP/2, and HTTP/3 with zero overhead when unset.
- `trace::Event::Tcp` to surface Linux `TCP_INFO` kernel metrics (RTT, cwnd,
  retransmits) when tracing is active.
- Prebuilt BoringSSL static archives (`leyline-bssl-x86_64-unknown-linux-gnu`
  and `leyline-bssl-aarch64-apple-darwin`, with `.sha256` checksums) attached
  to GitHub Releases for zero-C++-compile builds via `LEYLINE_BSSL_PATH`.

### Changed

- BoringSSL is pinned to `ea9f3a3`, the `boringssl_revision` in Chromium's DEPS
  at tag `158.0.8127.107`, and carries 7 patches. The new patch keeps
  `SSL_CTX_set_grease_sigalgs_enabled`, which this revision removed, so
  profiles from before Chrome 152 send the same ClientHello.
- **HTTP/2 and HPACK hot path:** unboxed `FastH2` state machine, synchronous
  framing without `yield_now` stalls, 25% `WINDOW_UPDATE` refill threshold,
  lock-free `ResponseRx` and `CommandRx` idle polling, zero-alloc dynamic
  headers (flat arena HPACK `DynamicTable`, zero-clone packed headers,
  two-symbol left-aligned Huffman decode, 32-bit Huffman encode, and SWAR
  header validation), and literal-without-indexing `:path`/extra headers to
  preserve cached HPACK tails.
- **HTTP/1.1, pool, and TLS 1.3 hot path:** unboxed `FastH1`, 16 KiB H1 read
  slab, DNS response cache, single-address Happy Eyeballs fast path, lock-free
  atomic fast paths on `CookieJar`/`Hsts`/`Outliers`/`Pool::memory`, 128-byte
  cache-line aligned pool shards, direct-to-`ReadBuf` TLS 1.3 `open_into`
  decryption, zero-copy `EVP_AEAD_CTX_seal_scatter` sealing, and vectored
  `RecordStream::poll_write_vectored`. Warm signed `POST` requests through
  `before_send` stay within 15 allocations/request (inline 30-byte header
  values, thread-local `HeaderMap` recycling, 1,400 B header+body coalescing,
  and an 8-slot URL cache).
- **Verified-TLS benchmarks:** updated [README.md](README.md) and
  [BENCHMARKS.md](BENCHMARKS.md) with 3-run medians and 95% confidence
  intervals across loopback, gateway, and Linux `tc netem` WAN suites
  (`2026-12-01-v031-*`).
- `SessionBuilder::run_per_core` now pins each worker thread to a distinct CPU
  (`sched_setaffinity`, supporting >1024 CPUs) on Linux when the worker count
  matches the process's allowed CPU set, and skips pinning whenever a tighter
  cgroup CPU quota caps `available_parallelism()` below the allowed CPU set.
- `Session::preconnect` now warms HTTP/1.1 connections (both `http://` and
  `Protocol::Http1` / HTTP/1.1-only HTTPS origins), resolves relative paths
  against `base_url`, returns `Kind::Config` for `https_only` violations,
  unsupported schemes, or `Protocol::Http2` with `http://` (and `Kind::Http2`
  when a strict `Protocol::Http2` origin negotiates HTTP/1.1), and is a no-op
  for `Protocol::Http3`, `Proxy::list`, or an already-busy HTTP/1.1 pool.
- Enforced RFC 9113 HTTP/2 header validation (rejecting `te` and other
  connection-specific fields in responses), coarse request deadlines, and peer
  HTTP/2 window accounting.
- Removed the unused C API from bundled `leyline-quiche`, documented every
  `unsafe` block across the workspace, added 5 Kani formal proofs (Huffman
  decode, packed header iteration, and `io_uring` buffer rings), and added the
  `tls_records` fuzz target for `leyline-bssl::records`.
- Companion crate `leyline-bssl` soundness updates: `SslRef::ciphers` now
  returns `Option<&StackRef<SslCipher>>`, `SslRef::set_enable_ech_grease` takes
  `&mut self`, and `X509StoreRef::objects` was removed.
- `SystemResolver` now caches DNS lookups in a process-global 30-second LRU
  cache; pass a custom `SessionBuilder::dns_resolver` if you need uncached or
  shorter-TTL resolution (see [UPGRADE.md](UPGRADE.md#upgrading-from-030-to-031)).
- `leyline-bssl-sys` now applies its BoringSSL patches directly in Rust instead
  of invoking `git init` and `git apply`, so published builds need only a C and
  C++ compiler.
- **Bundled `Session::profile_id()` values changed for all bundled browsers**
  because `brands.toml` is now hashed per brand instead of globally (so future
  brand additions do not churn unrelated `profile_id` values). `Session::load`
  continues to accept `0.3.0` saved sessions without `ProfileChanged`; code
  comparing `profile_id()` directly should refresh stored IDs (see
  [UPGRADE.md](UPGRADE.md#upgrading-from-030-to-031)).

### Security

- Zeroized TLS 1.3 traffic secrets, derived AEAD keys, and IVs in
  `leyline-bssl` (`Direction::drop` and key-derivation paths) via
  `OPENSSL_cleanse`.
- Reviewed OpenSSL advisories `CVE-2026-107494`, `CVE-2026-121482`,
  `CVE-2026-84785`, `CVE-2026-84786`, `CVE-2026-120665`, `CVE-2026-120666`,
  `CVE-2026-120667`, and `CVE-2026-123780` against the bundled BoringSSL
  revision (`ea9f3a34c397`); none apply.

## 0.3.0 - 2026-11-24

Leyline 0.3.0 cleans up the 0.2 API while keeping the same five core types (`Session`, `Tab`, `RequestBuilder`, `Response`, `Error`). It adds encrypted DNS (DoH) and TLS 1.3 ECH, expands TLS and transport controls, updates browser profiles through Chrome 158 and Firefox 160, and cuts 8–13% of user-space instructions per request on HTTP/1.1 and HTTP/2.

### Highlights

- **DNS-over-HTTPS & TLS 1.3 ECH**: built-in RFC 8484 DoH (`SessionBuilder::doh`, `Resolver::resolve_ech`) with TTL caching and `HTTPS`/SVCB parsing, paired with TLS 1.3 Encrypted Client Hello (`Tls::ech`, `Tls::ech_config_list`, `Response::ech_accepted`) and automatic RFC 9460 `retry_configs` recovery.
- **Transport, TLS, & proxy controls**: Unix domain sockets (`SessionBuilder::unix_socket`), network interface binding (`SessionBuilder::interface`), PKCS#12 and in-memory PEM mTLS (`Tls::client_cert_pkcs12`, `Tls::client_cert_pem`, `Tls::ca_pem`), hostname-only verification bypass (`Tls::danger_accept_invalid_hostnames`), custom proxy closures (`Proxy::custom`), and custom proxy headers (`Proxy::header`, `Proxy::headers`).
- **Request hooks & `http` crate interop**: `SessionBuilder::before_send` for per-attempt signing and request IDs, `RequestBuilder::build` / `Session::request_from` / `Response::into_http` for `http` and `tower` interoperability, `RequestBuilder::try_clone`, `RequestBuilder::protocol`, `Response::remote_addr`, `Response::from_cache`, `SessionBuilder::build_blocking`, and `SessionBuilder::{user_agent, header, basic_auth}` / `cookies(None)`.
- **Browser profiles**: added `Browser::Chrome158`, `Browser::Edge158`, `Browser::Brave158`, `Browser::Firefox160`, and `Browser::Opera140`.
- **Crawl, cookie, body, & testing ergonomics**: `Crawl::filter`, `Scope::Any`, configurable crawl bounds (`redirect`, `max_depth`, `max_url_size`, `max_sitemaps`, `max_crawl_delay`, `robots_max_age`, `dedup`, `dedup_min_words`), `crawl::Page::{headers, header}`, `cookie::Cookie::{new, builder, parse}`, `cookie::Jar::{insert, len, is_empty, cookies_for}`, `Body::{file, as_bytes, try_clone, next, content_length}`, `Events::last_event_id`, `Error::request`, `WebSocket::{version, headers}`, `profile::TcpProfile::{new, from_ja4t, ja4t, FromStr, Serialize}`, and `testing::Server::https_on` / `testing::Response::abort_after`.
- **Performance & footprint**: cuts 8–13% of user-space instructions per request on bare HTTP/1.1 and HTTP/2 workloads (4–8% with Chrome 146 profiles), reaching 1.44M HTTP/2 req/s (78 µs open-loop p99 with `run_per_core`) and 921k HTTP/1.1 req/s (28 µs p99). Drops the Linux `libstdc++` runtime dependency (`LEYLINE_BSSL_RUST_CPPLIB=stdc++` restores it) and shrinks zstd code size by ~230 KB. See [BENCHMARKS.md](BENCHMARKS.md).

### Breaking changes

Every changed call maps 1-to-1 in [UPGRADE.md](UPGRADE.md#breaking-changes-in-030).

- **Tiered modules**: power-tier types move off the crate root into `crawl::*` (`Crawl`, `Page`, `Respect`, `Scope`, `SkipReason`, `Purpose`, `Robots`, `RobotsSource`), `sse::*` (`Event`, `Events`), and `profile::*` (`Encoding`, `Fingerprint`, `HeaderPosition`, `RequestKind`, `TcpProfile`).
- **Getters & builders**: `cookie::Cookie`, `Link`, and `testing::Request` have private fields with getters; `testing::Request::text()` returns the body (`head()` returns the request line and headers); `cookie::Jar::store` takes the URL first; `Message::Ping` and `Message::Pong` carry `Vec<u8>` payloads (rejecting payloads over 125 bytes with `Kind::Request`).
- **Unified setters & types**: `HostLimits::max_pending` replaces `SessionBuilder::max_pending_per_host`, `Tls::min_version(TlsVersion)` replaces `tls12_min`/`tls13_only`, `Tls::pin_cert_sha256` replaces `pin_sha256`, `Tab::page` replaces `set_current`, `crawl::Respect::AiTrain` replaces `AiTraining`, `HeaderPosition::*SecChUa*`/`AfterSecFetchDest` fix typos, `leyline::relay_headers` moves to `Response::relay_headers()`, `trace::Metrics::new()` returns `Metrics`, `trace::Event::{Head, Sent, Summary}` use `StatusCode`/`Version`/`Option<&str>`, `proxy()` getters return redacted `Option<&Url>`, and `Stats` lookups take `impl IntoUrl`.
- **Stricter validation & defaults**: setting `user-agent` drops mismatched browser `sec-ch-ua*` client hints; download-only options (`sha256`, `progress`, `resume`) fail with `Kind::Config` outside `download_to`; unclean TLS closes without `close_notify` fail with `Kind::Io` (`UnexpectedEof`); `TcpProfile` rejects unknown fields and out-of-range values (`from_ja4t` starts from OS defaults); and `WebSocket::header` returns `None` for non-ASCII header bytes.

### Notable fixes & behavior changes

- Redirect hops from a `no_proxy`-bypassed host to a non-bypassed host on proxy pools now lease from the pool instead of connecting direct; `Proxy::custom` inside `Proxy::list` or `Proxy::identified` fails `build()` with `Kind::Config`, and `Proxy` is `UnwindSafe + RefUnwindSafe`.
- Single-flight `refresh_token` no longer aborts an in-progress renewal when one waiting caller cancels or times out.
- Idle pool reaping skips active HTTP/2 and HTTP/3 streams, `pool_idle_timeout` is enforced immediately on checkout, TLS resumption keys isolate proxy credentials and headers, and Digest nonce counters are scoped per session.
- `Crawl` and `Session::robots` honor explicit session `retry(0)`, `redirect`, `max_body_size`, and `HostLimits` concurrency settings; out-of-scope links count under `SkipReason::Scope`.
- Environment proxy loading reads `HTTP_PROXY`, `HTTPS_PROXY`, and `ALL_PROXY` independently with scheme-before-`ALL_PROXY` precedence and port-aware `no_proxy` matching; local `Kind::Body` stream failures are no longer retried as transport I/O errors; `Error::is_retryable` returns `true` for 429/502/503/504 `Kind::Status` errors.
- `SessionBuilder::basic_auth` scopes credentials to `base_url` like `bearer_auth`; `Session::save`/`load` persists `cookies(None)`; reused HTTP/1.1 connections report their own peer certificate and TLS version/cipher; `blocking::Session` reaches same-thread `testing::Server` instances; request deadlines of 2 s or more use a shared 250 ms coarse ticker; and minimum versions of `http` (1.4), `http-cache-semantics` (2.1.1), and `serde` (1.0.220) are raised.

## 0.2.0 - 2026-11-08

0.2 replaces most of the 0.1 API with fewer types: configuration moves onto `SessionBuilder` setters, and each job has one name. The [upgrade guide](UPGRADE.md) maps the changed 0.1.6 names. The sections below list new features, behavior changes, removals without a replacement, and fixes.

### Breaking changes

#### Upgrading from 0.1.6

See [UPGRADE.md](UPGRADE.md) for the migration steps and complete old-to-new API map.

### Added

- `SessionBuilder::run_per_core`, which runs one single-threaded runtime per CPU core for maximum request rate; the cores share cookies, cache, tokens and HSTS and keep their own connections.
- `RequestBuilder::text` and `RequestBuilder::bytes` send the request and read the decoded body in one `.await`.
- Resumable `RequestBuilder::download_to`, strong ETag checks, SHA-256 verification, and download progress callbacks. A dropped transfer is retried under the retry policy and resumes when the server sends a strong ETag.
- An opt-in, bounded HTTP cache with conditional revalidation, `Vary` matching, and mutation invalidation.
- `RequestBuilder::events`, `Events`, and `Event` for parsed SSE with `Last-Event-ID` recovery. The retry policy bounds reconnects in a row; each delivered event resets the count.
- `SessionBuilder::refresh_token` shares an asynchronous bearer-token refresh after concurrent 401 responses, scoped to the base URL origin.
- `Crawl::save` and `Crawl::load` preserve pending and buffered pages, duplicate history, crawl policies, and retry waits.
- `HostLimits`, `Page`, `Respect`, `Scope`, and `SkipReason` implement serde `Serialize` and `Deserialize`.
- A Chrome 157 profile, `Browser::Chrome157`, from Chrome 157.0.8103.38 on Linux and 157.0.8103.39 on macOS and Windows, with TCP and HTTP/3 captures for each desktop.
- A Brave (Chromium 157) profile, `Browser::Brave157`, from captures of Brave 1.99.55 (Chromium 157) on macOS, Linux, and Windows.
- Edge and Opera are `Browser` variants: `Browser::Edge145` to `Browser::Edge157`, and `Browser::Opera129` to `Browser::Opera139`, on the Chrome captures. `Browser::all()` lists them.
- A Firefox 159 profile, `Browser::Firefox159`, from captures of Firefox 159.0 on macOS, Linux, and Windows.
- `Browser` parses from its id with `FromStr`, as in `"chrome-154".parse()`. `Browser::chromium_major()` gives the Chromium base of a Chromium browser, and `Browser::next_hello()` gives the next distinct ClientHello in the same product.
- `session.save(path)` writes the browser, the profile id, the proxy URL without its password, the cookies, and the TLS tickets, Alt-Svc entries, and HSTS store as one JSON file. `Session::load(path)` returns a `SessionBuilder`; `build()` fails with `is_profile_changed()` when the saved profile id differs, then restores the connection state. `session.autosave(path, every)` saves on a cookie or state change and on `shutdown()`. `Session` implements `Serialize` and `SessionBuilder` implements `Deserialize`, so your own data goes beside the session in your own struct. Version 1 device files load.
- `session.to_builder()` returns a `SessionBuilder` with the session's settings and cookie jar. The new session shares the pool, the TLS session cache, the host limits, and the shutdown state with its parent. A new browser gets its own partition of the pool, and a change to a connection setting gives it a new pool.
- `SessionBuilder::ja3`, `ja4_r`, `akamai`, and `header_order` layer a fingerprint on the browser. The session reports the layered profile in `profile()` and `profile_id()`.
- `Retry::delay(attempt)` gives the backoff wait for a retry loop outside a request.
- `Fingerprint::from_json(text)` parses an echo service's JSON report, and `sent.diff(&observed)` lists the fields that differ.
- `RequestBuilder::websocket()` opens a WebSocket with the request's headers.
- `Session` implements `tower::Service` with the `tower` feature.
- `Redirect` converts from a `usize` limit, so `.redirect(3)` follows up to 3 redirects.
- A reference page on docs.rs for each core type: `Session`, `SessionBuilder`, `RequestBuilder`, `Response`, `Error`, `Browser`, `Platform`, `Proxy`, `Tab`, `Retry`, `Timeout`, `Redirect`, `cookie::Jar`, `Crawl`, and `trace::Trace`. The crate root is an overview with the job map.
- `AGENTS.md`, for coding agents that write code with Leyline.
- `docs/guide/bundled-profiles.md` lists every bundled profile and brand overlay, generated from the profile files.
- `Crawl::agent(name)` obeys the robots.txt group and meta robots name of a named crawler, and `Crawl::max_body_size(n)` reads pages larger than the session's cap without a new session.
- `blocking::Session` runs requests on the calling thread for code without an async runtime: `blocking::Session::new(builder)`, then `session.block_on(future)`, with every `Session` method through `Deref`. Its direct HTTP/1.1 connections read and write blocking sockets, and every timeout still applies. A blocking session is `Send` but not `Sync`; build one per thread.
- `leyline-bssl-tokio`: `RecordStream::try_map_io` moves a TLS 1.3 record stream onto another transport for the same connection.
- `Retry::budget` limits retries to a share of requests, so retries cannot multiply the load on an overloaded upstream or on the client itself.
- `HostLimits::max_pending` and `HostLimits::max_total_pending` limit the requests that wait for a slot. Without one, a request queue on `max_total_in_flight` past origin capacity lets every request reach the origin as its deadline ends, and goodput falls to zero.
- `pool_max_lifetime` stops reusing a connection a set time after it opened, so traffic moves after a DNS or load balancer change. Without it, a busy pool stays on the old address.
- `max_pending_per_host` limits the HTTP/1.1 requests that wait for a connection to one host. A request over the limit fails at once with the new `Kind::Overloaded`, which `gateway_status` maps to 503 and `retry` does not resend. The default is 1024, as in Envoy, so one slow host cannot hold an unbounded queue; `max_pending_per_host(None)` removes the limit.
- New connections to a host start on the next address of each family in turn, so a pool spreads its connections across every address DNS returns instead of opening them all on the first.
- An address that keeps failing to connect moves to the back of the dial order for 30 seconds, longer each time it fails again, so new connections stop waiting on a dead address.
- `TcpProfile` has one getter per value: `ttl()`, `mss()`, `window_size()`, `df()`, `window_scale()`, `no_delay()`, and `options()`.

### Changed

- A GET or other idempotent request with a replayable body, on an HTTP/2 connection idle past `http2_ping_after_idle`, is sent right after its liveness PING and does not wait a round trip for the ACK. A missing ACK fails the connection at `http2_ping_timeout`, and the request is resent on a new connection. Other requests still wait for the ACK.
- BoringSSL is pinned to `5b83e5d`, the revision in Chromium's DEPS at tag `157.0.8103.38`, with six carried patches. The CRL security backport is removed because the fix and its cleanup are included upstream.
- A browser profile id no longer includes `profiles/bare.toml`, so an edit to the bare profile does not change browser profile ids. A saved session from before this change reports a changed profile id.
- The bare profile advertises a 64 KiB HTTP/2 maximum frame size.
- `Body` is `Send + Sync` and is the one body type for requests and responses: `bytes_stream()` and the `tower` service both return it.
- A request uses less CPU: it parses its URL once, keeps its method, URL, and headers in typed values that the response shares, and TLS reads the socket in 16 KiB batches. [BENCHMARKS.md](BENCHMARKS.md#general-clients-over-http2) compares leyline with other HTTP clients over HTTP/2 and HTTP/1.1.
- HTTP/2 writes the requests that callers queue together in one write, and while requests wait for a stream slot it reads up to four frames before it writes.
- A session without a browser profile opens another HTTP/2 connection to a host when every open one is at the server's stream limit, up to `max_connections_per_host`. Before the server announces its limit, a connection takes 100 requests, as Chrome and Go assume. A browser profile keeps one connection per host unless `max_connections_per_host` is set, and `max_connections_per_host(1)` keeps any session on one.
- After a TLS 1.3 handshake, leyline seals and opens the connection's records itself and BoringSSL handles only the handshake and session tickets. A profile that sets a record size limit keeps BoringSSL's record layer, as does TLS 1.2.
- Sessions without a browser profile, client certificate, or custom CA files share one TLS context per trust setting. Each session keeps its own TLS session cache.
- Tracing has one `session.execute` span per request, and `pool.hit` is recorded on it. The `transport.*` and `pool.send_request*` spans are gone.
- An HTTP/1.1 or HTTP/2 response header value that is not valid UTF-8 reaches `Response::headers()` with its bytes unchanged. It was replaced with U+FFFD before.
- `Session::shutdown()` returns a future. It still cancels at once; `.await` it to wait until every autosave writer has made its last save. A call without `.await` warns.
- Brave, Firefox, Safari, and Safari on iOS 18 and later race HTTP/3 by default, as Chrome does, from their captured HTTP/3 hellos. Their profile ids change.
- Every session applies the built-in block rules. A Cloudflare or AWS WAF challenge counts against its proxy in a proxy list, and `Attempt::is_block()` sees it, without a `block_rules` call.
- `Error::kind()` is the one error classification. `Kind` gains `BodyLimit`, `Dns`, and `ProxyTarget`, and `Kind::gateway_status()`. A connect timeout is `Kind::Timeout`, and `is_connect()` stays true. `Display` and `Debug` of an `Error` print the kind. The variants are in a new order, so a `Kind` cast to an integer gives a different value; match on the variant instead.
- Every way to read a body decodes it: `bytes()`, `text()`, `bytes_stream()`, `write_to(writer)`, and `download_to(path)`. `RequestBuilder::decode(false)` gives every sink the bytes as sent and keeps the same `accept-encoding` on the wire.
- Every sink stops at `max_body_size`, raw streams included. `RequestBuilder::max_body_size(n)` replaces the session's value for one request, `.stream()` responses included. A body over the cap is `Kind::BodyLimit`, and the message names `max_body_size`.
- Each retry waits between half of and all of the computed backoff (equal jitter). A request that never reached the server, one whose TLS handshake timed out included, is retried for any method.
- Each attempt takes the request's own proxy, else the session's proxy or proxy list. In 0.1, a rotation list replaced a request's own proxy on retries.
- `build()` checks the settings, so a bad proxy URL fails there and not at the first send.
- Each `SessionBuilder::trace` call adds a hook beside the earlier ones, including a hook that the parent session carries into `to_builder()`.
- `error_for_status()` borrows the response, so the body stays readable after a status error.
- `query`, `form`, and `Tab::submit` use the standard `Borrow<(K, V)>` bound instead of a custom pair-conversion trait. Pass owned `(key, value)` tuples or references to them. Explicit generic arguments change from `<I, P>` to `<I, K, V>`; inferred calls need no changes.
- `RequestBuilder::header_order` takes any iterator of strings, as `SessionBuilder::header_order` does.
- `Response::text_with_charset` needs the `charset` feature. Without it, the method ignored its argument. `text()` stays in every build.
- `leyline::get(url)` returns a `RequestBuilder`, so request settings, `.text()`, and `.bytes()` chain before `.await`.
- `multipart::Part::file` and `Form::file` return `leyline::Result`. A file that cannot be opened is `Kind::Io`.
- `TcpProfile` fields are private; read them through its getters.
- `TlsContext::new(browser, min_version)` replaces `TlsContext::from_profile`, whose profile argument no caller outside the crate could build. A build with only `--cfg leyline_unstable_bssl` compiles again.

### Removed

- `leyline-bssl` and `leyline-bssl-tokio` drop the functions and constants that `leyline-http` and `leyline-quiche` never call, about 5,900 lines. Code that calls these crates directly may need the BoringSSL calls from `leyline-bssl-sys` instead.

### Fixed

- `pool_idle_timeout` now closes idle connections on a session with no traffic. Before, they stayed open until the next request.
- A response with several `Transfer-Encoding` lines is now read as one list, and `chunked` must end it exactly once. Before, only the first line counted, so `chunked` then `gzip` was framed as chunked, a response desync risk.
- A session that talks to more hosts than `max_connections` no longer collapses. Eviction scanned every entry under one write lock and closed sockets inside it; at 20,000 hosts and 300,000 req/s on the default limit this held the client to about 190,000 req/s with latency of many seconds. The pool now has up to 64 shards, and sockets close outside the lock.
- An HTTP/2 connection that uses its last stream id now retires, and later requests move to a new connection. Before, the connection stayed in the pool and every later request to that host failed.
- `retry(n)` now reaches the origin at most `n + 2` times for an idempotent request: one resend on a stale pooled connection for the first attempt only. Before, every attempt could resend, up to `2 * (n + 1)` times.
- HTTP/2 requests no longer wait until their deadline when more than 1,024 requests queue on a connection and the queue drains in a batch. A sender that waited now wakes the next one, and every waiting sender fails at once when the connection ends.
- Dropping a session that uses `Proxy::identified` frees the per-proxy identity sessions and their TLS contexts; before, each derived session kept the pool alive through a reference cycle.
- A connection failure no longer evicts the healthy HTTP/2 or HTTP/3 connection that replaced the failed one in the pool.
- A retry that reuses a pooled connection is treated as a pooled attempt: it is replayed after a failure and reported as reused.
- HTTP/1 rejects malformed status-code widths and version tokens, discards the failed connection, and does not replay a malformed response.
- The HTTP/2 reader builds with the minimum supported `tokio-util` version.
- Reject malformed HTTP/2 response fields and invalid or repeated Content-Length fields instead of accepting incomplete metadata. Apply the shared field validation to HTTP/3 responses and trailers.
- Reject HTTP/2 connections whose server preface does not start with SETTINGS, and server push after acknowledgement of disabled push.
- An HTTP/2 server that sends `SETTINGS_ENABLE_PUSH` with a value other than 0 fails the connection with PROTOCOL_ERROR, as RFC 9113 section 6.5.2 requires.
- A malformed PRIORITY frame or a zero WINDOW_UPDATE increment on a stream resets only that stream. These errors closed the whole HTTP/2 connection.
- Concurrent connections to one host and port share a single DNS lookup, including the HTTP/2 and HTTP/3 legs of `Protocol::Race`.
- `download_to` syncs its resume checkpoint at most once a second, writes every chunk that is already received in one blocking call, and hashes a saved prefix while the resume request is in flight. A 256 MiB download over loopback on an M-series Mac went from about 54 MiB/s to about 1,250 MiB/s.
- `download_to` finishes a saved prefix of unknown length when the server answers the resume with 416 and `Content-Range: bytes */N` that equals the prefix. It failed with 416 on every retry.
- An HTTP/2 RST_STREAM or WINDOW_UPDATE overflow that arrives after END_STREAM no longer discards a streamed body that is still queued for the reader.
- Benchmark clients use rustls 0.23.46, which fixes certificate decompression, session debug, key-exchange hint, and ECH rejection advisories. Leyline's TLS backend remains BoringSSL.
- `Session::stats()` counts one HTTP/2 or HTTP/3 checkout per request. It counted again when a request opened a connection.
- The `Debug` output of a response fingerprint printed the `authorization` and `cookie` values it sent. `Fingerprint` prints them as `***`.
- A zstd body whose frame declares a window over 8 MiB fails to decode, the limit RFC 9659 sets for the `zstd` coding.
- Cookie `Expires` dates with an hour over 23, a minute or second over 59, or a year before 1601 are ignored, as RFC 6265 requires.
- HTTP/2 and HTTP/3 fail a response after 16 informational (1xx) responses, as HTTP/1.1 already did.
- An HTTP/1.1 chunk-size line follows RFC 9112 section 7.1: a sign, non-hex characters, whitespace before the size, or anything other than spaces, tabs or `;` after it is a protocol error.
- A padded HTTP/2 DATA, HEADERS or PUSH_PROMISE frame too short for its fixed fields is a FRAME_SIZE_ERROR, as RFC 9113 section 4.2 requires; padding longer than the rest of the frame is a PROTOCOL_ERROR.
- `Response::bytes()` on a streamed response decodes each chunk as it arrives, so a corrupt compressed body fails at its first bad chunk.

## 0.1.6 - 2026-10-23

### Added

- A Brave (Chromium 156) profile, `Browser::Brave156`, from captures of Brave
  1.98.60 (Chromium 156) on macOS, Linux, and Windows.
- A Chrome 156 profile, `Browser::Chrome156`, from captures of Chrome
  156.0.8078.48 on macOS, Linux, and Windows.
- `ChromiumBrand::Opera` covers Chrome 154 and sends Opera 138 there.

### Changed

- `Browser::default()` and `Browser::latest(Family::Chrome)` send Chrome 156, and
  `Browser::latest(Family::Brave)` sends Brave 156.
- BoringSSL is pinned to `2ea3200`, the `boringssl_revision` in Chromium's DEPS
  at tag `156.0.8078.47`, and carries 6 patches.

### Fixed

- An HTTP/2 connection whose peer stopped reading kept taking new requests
  when the request it stalled was small enough for the socket buffers to
  hold, so each later request on it waited for its own timeout. A request
  that times out before its response headers arrive now makes the pool send
  a `PING` before it reuses that connection, and the pool opens a new
  connection when the `PING` gets no answer within `h2_ping_timeout`.

## 0.1.5 - 2026-10-13

### Added

- `Session::crawl` returns `Crawl`, a polite stream of `CrawlPage`s that obeys
  robots.txt and each page's robots rules by default, with five settings:
  `ignore_robots()` turns them off; `respect(Respect)` adds AI-training
  opt-outs (`AiTraining`); `scope(Scope)`; `limit(pages)`; and
  `host_limits(HostLimits)`. By default it sends one request at a time and one
  a second per host where the session's own `HostLimits` leave it unset,
  pauses a host on 429 or 503 and tries the page up to three times, sends
  every request through both the session's own `HostLimits` and the crawl's
  pace, keeps the site's `Crawl-delay` out of the session's own requests,
  waits out a robots.txt outage before it skips a site, reads sitemaps,
  follows redirects as links, and drops error pages, files, block pages, and
  copies by canonical URL or text, preferring the canonical page over an alias
  found first. `CrawlStats` counts each `SkipReason`.
- `Session::robots` and `Robots` read robots.txt by RFC 9309: group matching,
  with every group record (including `Crawl-delay`, `Content-Signal`, and
  `Content-Usage`) closing the run of `User-agent` lines, longest match with
  `*` and `$`, percent-encoding, the 4xx and 5xx rules, up to five redirects,
  and a 512 KiB limit. `Robots` also reads `Content-Signal` and the IETF draft
  `Content-Usage` as `Purpose`, `Crawl-delay`, and `Sitemap` lines;
  `Robots::allows_use` takes the URL.
- `html::text` returns the visible text of a page, one block per line, with
  `<pre>` kept as written and script, style, and head text left out. An
  unclosed `<head>` ends at the first element that cannot be in it.
- `html::Directives` reads `noindex`, `nofollow`, `none`, and `noai` from
  `<meta name="robots">`, a meta tag named for the agent, and
  `X-Robots-Tag`. `html::canonical` returns the page's canonical link.
- A Firefox 158 profile, `Browser::Firefox158`, from captures of Firefox 158.0
  on macOS, Linux, and Windows.

### Changed

- `html::links`, `html::forms`, and other readers built on the HTML scanner
  now keep text after a comment or a bare `<` (`<a>a < b</a>` gives `a < b`),
  skip `</` followed by a non-letter to the next `>`, and keep a namespace
  prefix in tag names (`fb:like`), as the HTML standard does.
- A `HostLimits::host` override now applies to IPv6 literal hosts; before, it
  never matched them.

- `leyline-bssl-sys` compiles BoringSSL with the `cc` crate from the source
  lists BoringSSL ships, so a build needs only a C and C++ compiler and Git:
  no CMake. On Windows, NASM is optional; without it the build links the
  NASM objects that ship in the crate. The CMake-only variables
  `CMAKE_TOOLCHAIN_FILE`, `CMAKE_GENERATOR`, and
  `LEYLINE_BSSL_COMPILER_EXTERNAL_TOOLCHAIN` no longer apply; use `CC`,
  `CXX`, `CFLAGS`, and `CXXFLAGS`. The build rebuilds BoringSSL when its
  source, the compiler, or the compiler flags change, and reuses the cached
  library otherwise, so a restored build cache never links a stale BoringSSL.

## 0.1.4 - 2026-10-08

### Added

- A Brave (Chromium 155) profile, `Browser::Brave155`, from captures of Brave
  1.97.56 (Chromium 155) on macOS, Linux, and Windows.
- A Chrome 155 profile, `Browser::Chrome155`, from captures of Chrome
  155.0.8059.40 on macOS, Linux, and Windows.
- `ChromiumBrand::Opera` covers Chrome 153 and sends Opera 137 there.

### Changed

- `Browser::default()` and `Browser::latest(Family::Chrome)` send Chrome 155, and
  `Browser::latest(Family::Brave)` sends Brave 155.
- BoringSSL is pinned to `b780f19`, the `boringssl_revision` in Chromium's DEPS
  at tag `155.0.8059.39`, and carries 6 patches.

## 0.1.3 - 2026-10-06

### Security

- A saved TLS session restored into a session with different trust
  settings could resume there, and a resumed handshake skips the
  certificate check, so pins and custom roots did not apply to it. Each
  saved TLS session is now bound to the trust its session loaded: the
  pins, the contents of every root from `add_ca_der`, `add_ca_file`,
  `SSL_CERT_FILE`, and `SSL_CERT_DIR`, and the contents of the client
  certificate and key, hashed from the same bytes the TLS context loaded.
  It resumes only in a session that loaded the same trust, and
  `Session::fresh_pool` keeps the trust of the session it copies. Saved
  state contains TLS session secrets; store it with the same protection
  as credentials. A saved ticket for a proxied connection no longer holds
  the proxy user name; it holds a hash of the proxy credentials, as the
  accounts guide states.

### Added

- `RequestBuilder::read_until(limit, done)` streams the response and returns
  a `PrefixRead`: the decoded prefix and a `StopReason` (`PredicateMatched`,
  `LimitReached`, or `EndOfBody`). It keeps the request's redirects, retries,
  authentication, host limits, and `error_for_status()`.
  `Response::read_until` keeps its signature, and now calls `done` only
  after a chunk that adds decoded bytes, as `RequestBuilder::read_until`
  does.
- `examples/stock_monitor.rs`.

### Fixed

- A `.stream()` body that failed on a timeout, a decode error, or shutdown
  kept its connection and, for a decoded body, its host-limit slot until
  the caller dropped the stream. The failed stream now releases both at
  once, and the trace reports the real outcome instead of `Dropped`.
- `WebSocketBuilder::connect` and `Session::preconnect` ignored
  `Session::shutdown()`. Both now fail with the shut-down error after
  shutdown, including a preconnect that would do nothing, and a WebSocket
  handshake takes a host-limit slot while it runs. An established
  WebSocket connection stays open.
- An HTTP/2 connection whose peer stopped reading blocked the whole
  connection inside a socket write: no response, reset, ping, or shutdown
  got through. The connection now keeps reading and cancelling while
  output waits, stops taking new work and reading new frames while its
  write buffer is full, and parks an upload instead of queuing it past
  that budget. After a second without write progress it takes no new
  requests, so the pool opens a fresh connection and queued requests are
  refused unsent and retried there; it closes once no stream needs it.
- An HTTP/3 connection waiting for stream credit moved every queued
  request into an unbounded queue, and each failed stream started a task
  that could wait forever on a full body channel. Queued requests now stay
  in the bounded request channel, and a failed stream reports its error
  through a reserved slot.
- An HTTP/1.1 upload did not read the response until the whole request
  body was sent, so a server that answered 413 early and stopped reading
  left the request hanging until its timeout. Leyline now reads the
  response while it uploads, stops the upload at a final response or when
  the server closes its side, and closes that connection. A body that
  yields many chunks without pausing no longer keeps the request from
  seeing the response, its timeout, or shutdown.
- A streamed HTTP/2 or HTTP/3 upload whose body yielded empty chunks
  without pausing kept its upload task running after the request was
  cancelled. The upload task now yields on an empty chunk and stops when
  the request is gone.
- A cookie attribute value over 1024 octets is now ignored, as RFC 6265bis
  requires, and the jar refuses cookies past the size limits from every
  source, including `extend_from` and saved jars.
- An HTTP/2 response that ended with trailers skipped the
  `Content-Length` check, so a short body arrived as a success. It now
  fails like a short body without trailers.
- A `Body::stream` with a declared length that produced more or fewer
  bytes sent a malformed request over HTTP/2 and HTTP/3. Every protocol
  now fails the request with a body error and sends nothing past the
  declared length.
- `Jar::autosave` and `Device::autosave` lost the last change when the
  runtime stopped before the autosave task first ran. The final save now
  runs in that case too.
- `TestServer::next_request` returned a request only after the
  response's `delay`, just before the reply went out. It now returns the
  request when it arrives, as documented.
- `error_for_status` over HTTP/1.1 waited for a small error body with no
  error-body timeout, so a stalled 500 with a short `Content-Length` ran to
  the `total` timeout and returned `Kind::Timeout` without the status. The
  error-body window now bounds that read, and the error keeps the status and
  the bytes received.
- `error_for_status` over HTTP/1.1 read error bodies up to 64 KiB regardless
  of `max_error_body`. It now reads at most `max_error_body` bytes with the
  response, and never more than `max_body_size`. An error body that Leyline
  does not decode, with compression turned off or an unknown coding, keeps
  its `Content-Encoding` header.
- A status error whose body read timed out or failed dropped the bytes
  already decoded. It now keeps them.

### Changed

- An HTTP/2 request whose header list size (RFC 7541 §4.1: name, value,
  and 32 octets per field) is larger than the server's
  `SETTINGS_MAX_HEADER_LIST_SIZE`, or than 256 KiB when the server sets
  none, now fails before any of it is encoded or sent. Buffered
  HTTP/2 uploads use DATA frames no larger than the free space in the
  connection's 64 KiB output budget, even when the server allows larger
  frames.
- The timeout guide now states that `read` and `body` apply to a
  `.stream()` response and to a body the transport delivers in pieces; a
  body the transport buffers is bounded by `response_header` and `total`.
- `Response::download_to` commits on a blocking thread after the body is
  written and synced: a future dropped before the commit starts leaves the
  target unchanged, and a commit that has started finishes. A
  directory-sync failure after the rename says that the target was
  already replaced.
- Over HTTP/1.1, a `.stream()` body dropped before its end closes the
  connection. Leyline drains the rest only for `error_for_status` error
  bodies, up to `max_error_body` bytes.

## 0.1.2 - 2026-10-05

### Security

- `leyline-bssl-sys` carries BoringSSL's fix for CVE-2026-35189. A peer
  certificate with many `nameRelativeToCRLIssuer` CRL distribution points
  could make certificate verification allocate memory without bound. CRL
  distribution points that use a relative name are now ignored.

### Added

- A Firefox 157 profile, `Browser::Firefox157`, from captures of Firefox 157.0
  on macOS and Linux.

### Changed

- `leyline-bssl-sys` ships pre-generated BoringSSL bindings for each
  supported target, so a build no longer compiles or runs `bindgen`, and
  links the BoringSSL source into the build directory instead of copying
  it. Cold builds are faster. To generate the bindings at build time, for
  example for another target, enable the new `bindgen` feature. CMake uses
  the Ninja generator when `ninja` is on `PATH` and `CMAKE_GENERATOR` is
  not set.

### Fixed

- `leyline-http` builds again with default features off and `http3` left
  out. 0.1.1 did not compile in that configuration.
- `RequestBuilder::send` boxes its request state, so nesting a few requests
  in one task no longer overflows a 2 MB thread stack.
- `RetryPolicy::retry_unsent(true)` no longer replays a non-idempotent
  request after a redirect leg got a response. A connection failure on a
  later leg used to resend the original request, for example a POST that
  the server had already processed and answered with a 303. A 401 digest
  challenge does not count as an answer, so a request whose authorized leg
  could not connect is still retried.
- `error_for_status` reads and decodes at most `max_error_body` bytes of an
  error response, within the error-body timeout, on HTTP/1.1, HTTP/2, and
  HTTP/3. It used to read and decode the whole body first, so a large, slow,
  or highly compressed error body ran to the body timeout or returned a body
  error instead of the status error. A response below 400 is still read in
  full, with its trailers and connection reuse. The error's headers no longer
  list a `content-encoding` that its decoded body does not have.
- Each `Browser` variant keeps a fixed discriminant, listed in
  `profiles/browser_ids.toml`, so adding a profile no longer changes the
  value of the variants after it.
- The `leyline-bssl-sys` build script reruns when a patch is added to
  `patches/`. Before, a new patch was not applied to an existing build
  directory.

## 0.1.1 - 2026-10-02

### Changed

- `Session::new()` and `Session::default()` build a plain session.
  `Session::browser(browser)` is the one-line browser session:
  `Session::browser(Browser::default())` is the newest bundled Chrome on
  Windows, which `Session::new()` built before. A browser takes the first
  platform its own profile covers, so a mobile browser gets its mobile
  platform, with or without the builder.
- A plain session never sends browser-only headers (`sec-*`, client hints,
  `upgrade-insecure-requests`, `priority`), for any preset.
- On a browser session, `SessionBuilder::user_agent` drops the `sec-ch-ua`
  client hint, so the user agent and the hint never disagree.
- Firefox `accept-language` weights follow Firefox: equal steps from 1, as in
  `en,ja;q=0.5` and `de-DE,de;q=0.7,en;q=0.3`.
- A session with a browser and no `protocol` call takes its protocol policy
  from the profile: it races HTTP/3 when the `http3` feature is on and the
  profile's `[h3]` table sets `race = true`.
- Sessions derived with `with_identity` share the parent's connection pool,
  HSTS store, and `Alt-Svc` knowledge, in a partition per profile, instead of
  opening a new pool.
- Converting an `io::Error` that wraps a `leyline::Error` returns the wrapped
  error with its own kind instead of `Kind::Io`.

### Added

#### Sessions and requests

- `leyline::get(url)` sends one GET from a plain session.
- `SessionBuilder::base_url`, `bearer_auth`, `user_agent`, and `languages`.
  With a `base_url`, the session token goes only to the base URL's origin. `Session::with_base_url` derives a session with another base.
- `RequestBuilder::error_for_status()` turns a `4xx` or `5xx` into an error
  after the retries, and keeps the headers and the start of the body.
  `CompressionConfig::max_error_body` caps the kept body (64 KiB by default)
  for `error_for_status` and `download`, and `TimeoutConfig::error_body`
  bounds its read (10 s by default, and never past the `total` timeout).
  Decompression stops at the cap. The kept body is cut at the smaller of
  `max_error_body` and `max_body_size`, with or without content-encoding.
- `RequestBuilder::download(path, limit)` and `Response::download_to` write
  the decoded body through a temporary file, so the path holds the whole
  body or nothing; a declared `Content-Length` over the cap is refused before
  reading. `Response::into_decoded_stream` and `copy_decoded_to` stream the
  decoded body under a limit.
- `RequestBuilder::pages()` follows `Link: rel="next"`, and counts the first
  URL as fetched, so a redirect does not repeat the first page.
  `Pages::limit(max)` stops after `max` pages; there is no default limit;
  `Response::link(rel)` and `links()` parse `Link` headers.
- `RequestBuilder::cookie_jar`, `initiator`, and `tag`. `Response::attempts()`
  and `Response::proxy()`.
- `TimeoutConfig::body(duration)` bounds the time to read a whole body,
  counted from the first read of the body.
- `Session::shutdown()` stops every clone of a session, including bodies
  being streamed; `Error::is_shut_down()` names that error.
- `relay_headers(headers, RelayBody)` and `Response::relay_headers` return the
  headers to forward from a proxy or a service. `proxy-authenticate` and
  `proxy-authorization` are dropped as hop-by-hop. `RelayBody` is
  `#[non_exhaustive]`. With `RelayBody::Decoded`,
  `Response::relay_headers` keeps `content-encoding` when the session did not
  decode the body.
- `RequestBuilder::download` and `Response::download_to` keep the permission
  bits of a target file that already exists, never setuid, setgid, or sticky
  bits.
- `multipart::Part::file(path)` reads a file part that takes a MIME type.

#### Errors and retries

- `Error::category()` returns one `ErrorCategory` per failure, with
  `as_str()` and `gateway_status()`. `Error::is_connect()` agrees with it. `Error::is_dns()`, `is_proxy()`, and
  `is_body_limit()` refine it. `Error::find()` reaches a leyline error inside
  any error chain, such as a tower `BoxError`. `leyline::Error` converts from
  `url::ParseError`.
- A status error keeps `headers()`, `header(name)`, `body()`, `body_text()`,
  `attempts()`, and `proxy()`, and carries the retry policy's view of its last
  response: `retry_after()` and `retries_exhausted()`.
- `RetryPolicy::retry_if(predicate)`, `wait_header(name, WaitFormat)`,
  `retry_unsent(true)`, `skip_blocks(rules)`, `backoff(attempt)`, and
  `rotate_proxies(list)`. A `wait_header` wins over `Retry-After`.
  `retry_unsent(true)` retries any method after an error the server did not
  process: DNS, connect, TLS, proxy, a connect timeout, an HTTP/2
  `REFUSED_STREAM` reset, or an HTTP/3 request the server reports as not
  processed. An HTTP/3 request the server rejects twice is retried on the
  same connection.
- `RetryPolicy::transient()` caps a server-requested wait at 60 s
  (`max_retry_after`). `Error::retries_exhausted()` is `true` when the policy
  wanted another try and did not make it: no retries left, a server wait above
  `max_retry_after`, or a wait or backoff longer than the time left.
- A streaming request body that was never read, for example after a connect
  error, is retried.

#### Proxies, crawling, and blocks

- `SessionBuilder::host_limits(HostLimits)`: requests in flight and per second
  per origin, overrides per host, a total cap, and `pause_on(statuses)` to
  stop new requests to an origin for the wait the server asks for, read from
  the retry policy's wait headers or `Retry-After`. `pause_for` sets the pause
  when the server asks for none (60 s), and `max_pause` caps a requested
  pause (24 h). A streamed request holds its slot until its body ends; a
  streamed body ends at its first error and releases the slot. A failed
  attempt releases its slot before the retry wait.
  `Session::host_stats()` reports requests in flight and waiting per origin.
- Host limits admit each redirect hop against its own origin. `pause_on` and
  proxy-pool strikes apply to the origin that sent the response. A request
  waits for its origin slot, then for any pause and its next rate slot, then
  the total slot. No request holds a total slot while it waits for a pause or the rate spacing. The spacing is
  measured at admission, and a pause is checked again just before admission.
  A request that loses its turn while it waits for the total slot waits
  again. A host name with a trailing dot
  is the same host. Each session built from a `HostLimits` value has its own
  counters, shared by its clones and derived sessions.
- `ProxyPool`: sticky proxies, bans after repeated failures, rotation on block
  rules, and `ProxyPool::identified` to pin a browser identity to each proxy,
  each proxy with its own cookie jar, also when two proxies share an
  identity. `ProxyPool::identified` on a session without a browser fails at
  `build()` with `Kind::Config`. `ProxyPool::stats()` reports health.
  Identity sessions share one connection pool, partitioned by profile.
- `Response::block()` reports a bot-protection challenge from vendors'
  response headers. `BlockRules::from_toml`, `statuses([..])`, `extend`, and
  `check` define and apply your own rules; one `BlockRules` value drives
  `skip_blocks`, `rotate_on_block`, and `check`.
- `PoolStats::busy` and `PoolStats::idle`.

#### Browser sessions, tabs, and devices

- `HeaderAnchor::BeforeCchUa` places a header before `sec-ch-ua`, where
  Chrome sends the client hints a site asked for.
- `Session::tab()` returns a `Tab` that keeps the current page: `open`,
  `follow`, `submit`, `submit_form`, `fetch`, `xhr`, `post_json`, and
  `subresource` send the page as the initiator. A tab with no page refuses
  script requests.
- `Jar::save_to`, `load_from`, and `autosave` keep a jar on disk.
  Jar and device files are versioned, `{ "version": 1, .. }`, and are written
  with mode `0600` on Unix (default ACLs on Windows). `autosave(path,
  interval)` saves at most once per `interval` after a change, and saves
  again when the runtime shuts down.
- `Device` holds a browser device (identity, frozen profile, `profile_id`,
  user agent, proxy and `proxy_password_env`, languages, jar, browser state,
  current page, and caller data in `app`) and reopens it as the same session.
  `Device::check` refuses a session that differs, and `strict` refuses a
  device without a pinned profile or a proxy. `Device::autosave` keeps the
  device and its jar on disk. Serializing a `Device` with
  `proxy_password_env` set never writes the proxy password; `DeviceAutosave::update` and `track` change it.
  It takes a `Duration` or `DeviceAutosaveOptions`, whose `state_interval`
  (300 s by default) saves the connection state on a period.
  `SessionBuilder::expect_profile_id` and `Error::is_profile_changed()` catch
  a changed profile.
- `Session::state()` returns `SessionState`: TLS session tickets, HTTP/3
  `Alt-Svc` knowledge, and the HSTS store. Sessions keep an HSTS store, and
  learn no HSTS entry when certificate verification is off. Saved TLS session
  keys for an authenticated proxy hold the proxy user name, never the
  password or a value derived from it.
- `Browser`, `Family`, `Platform`, `ChromiumBrand`, `Identity`, `ProxyUrl`,
  and `leyline::Url` implement serde; the profile enums have stable string
  ids. `SessionIdentity::to_identity()` and `profile_id()`.
- The `html` feature (on by default, and it enables `multipart`):
  `html::forms`, `Form::find`, `html::meta`, and `html::links`. Forms follow
  the browser rules: `form="id"` controls (the first element with that id),
  disabled fieldsets (only the first `<legend>` that is a direct child is
  exempt), disabled `<optgroup>` options left out, a list-box `<select size>`
  with no selected option left out, one checked radio button per name, line
  breaks in names and values converted to CRLF, and every HTML named
  character reference.
  `Form::set` replaces every value of a name. `Tab::submit_form` encodes the
  fields as the form's `FormEnctype` says (URL-encoded, `multipart/form-data`,
  or `text/plain`) and resolves the action against `<base href>`.

#### Tracing, audit, and testing

- `Trace::summary` receives one `trace::Summary` per request, and
  `Trace::body` one `trace::BodyEnd` per streamed body. `trace::Metrics`
  counts requests, statuses, error categories, attempts, body outcomes, and
  latency; `trace::Fanout` sends events to several traces.
- `AuditData::compare(&audit::Observed)` compares a session's JA4, JA3,
  HTTP/2 fingerprint, request headers, and header order
  (`FingerprintReport::header_order`) with an echo service report. A header
  the service did not echo is `FieldOutcome::Absent`, which counts as a
  mismatch.
- The `test-util` feature adds `leyline::testing::TestServer`, a local HTTP or
  HTTPS server with a private CA that records requests, with delayed and
  chunked responses. `TestServer::http_on(listener, handler)` serves on your
  own listener. `RecordedRequest` has `raw` (the request head as received),
  `request_line`, `header_values`, `header_count`, and `text`;
  `TestResponse::close` closes the connection after the response.
  `leyline::redact_url` exposes the crate's URL redaction.

### Fixed

- `leyline-http` requires `tokio-util` 0.7.5, the first version with the
  owned cancellation future it uses; 0.7.0 to 0.7.4 failed to build.
- A request that follows a URL the server chose (a `pages()` next link,
  `Tab::follow`, or `Tab::submit_form`) drops the session credentials when
  its origin differs from the page it came from, as a redirect does: the
  `Authorization`, `Cookie`, and `Proxy-Authorization` defaults and the
  session bearer token.
- On HTTP/2 and HTTP/3, a `Host` header you set is not sent; the request
  authority carries the host.
- `HeaderStyle::Bare` is the header shape of a plain session. `HeaderStyle`
  variants have fixed discriminants.
- A browser session's connection to an origin that speaks only HTTP/1.1 sends
  the profile's own ClientHello (its ALPN list and ALPS) and carries the
  request on that connection, as a browser does. Before, Leyline dialed a
  second connection that offered only `http/1.1`, a ClientHello no browser
  sends, and a streamed request body to such an origin failed.
- A plain session sends no `accept-language` unless you set languages or the
  header. A `socks5://` proxy set on the builder or in a `ProxyPool` without
  the `socks` feature fails at `build()`.
- A request with an initiator page computes `sec-fetch-site` and `Origin`
  from that page even when the referrer policy sends no `Referer`, as when an
  https page requests an http URL. A navigation with an initiator is a link
  navigation: it sends the computed `sec-fetch-site` and a `Referer` in the
  position each browser sends it. A navigation without one is a typed URL, as
  before.
- A header template value whose placeholders all render empty is not sent. A
  plain session no longer sends empty or Chromium-only client hints when a
  preset is set.
- A plain session's `accept-encoding` lists only the codings that are compiled
  in and enabled in its `CompressionConfig`, and is omitted when none are.
- HTTP/3: a queued request whose caller has gone is not sent, and responses
  report their connection timing and reuse.
- HTTP/2 and HTTP/3 do not send a caller's `host` header next to the
  `:authority`.
- `ProtocolPolicy::Race` skips HTTP/3 for 5 minutes for an origin and proxy
  pair after an HTTP/3 connection to it fails. The `Http3` policy error names
  the missing `socks` feature when that is the cause.
- A proxy that reports it could not reach the origin (SOCKS5 replies 3 to 6,
  `CONNECT` 502 or 504) gives `TlsError::ProxyTargetUnreachable` with a
  `ProxyReply`; `Error::is_proxy()` is false for it. A timeout while reaching
  a proxy on the TLS path is a proxy error and still a timeout.
- A body-limit error names the limit that applied: the session's
  `max_body_size` or the caller's limit.
- Dropping an HTTP/1.1 streamed response releases its connection and the
  per-host connection slot at once, even while the server sends nothing.
- `LeylineService` streams the decoded body, reads a `ProxyConfig` from the
  request extensions, and puts the final `Url`, `HttpVersion`, and
  `ResponseTiming` in the response extensions. `Session::execute` reads the
  same request extensions.
- Saving a jar skips expired cookies, and loading one skips expired cookies,
  keeps the newest of two cookies in one slot, and applies the cookie limits.
  Each cookie's last-access time survives a save, so eviction order survives
  a restart. A jar that 0.1.0 serialized with serde still deserializes.
- HTTP/2: a request that the caller cancels while it waits for a stream slot
  is not sent. Before, the driver sent it when a slot became free.
- HTTP/2: a streaming request body buffers at most 256 KiB ahead of the
  peer's flow-control window, the same limit HTTP/3 uses. Before, a stalled
  peer let the driver buffer the whole body. The body stream is first polled
  when the request starts on the wire, not when it is queued.
- HTTP/2: when the caller drops a request whose upload has not finished, the
  driver resets the stream with `CANCEL` and stops polling the body.
- HTTP/2: when every stream slot is in use, at most one request waits inside
  the driver. Later requests wait in the bounded command queue, and the
  caller's timeout applies to that wait. Pings use their own queue, so a pool
  liveness ping does not wait behind queued requests.
- The pool remembers that an origin negotiated HTTP/1.1 for 10 minutes, then
  offers HTTP/2 again. It keeps at most 1024 such origins.

### Build

- The minimum `tokio` is 1.37 and the minimum `enum_dispatch` for
  `leyline-quiche` is 0.3.13. Leyline did not compile against the older
  versions the 0.1.0 manifests allowed.

## 0.1.0 - 2026-09-30

First public release.

### Build

- `leyline-bssl-sys` supports `x86_64-unknown-linux-musl` and
  `aarch64-unknown-linux-musl`. A musl build needs a musl C and C++
  toolchain. When you cross-compile for Linux, the build script finds the
  target compiler on `PATH` if `CC_<target>` and `CXX_<target>` are not set.
- `leyline-bssl-sys` builds BoringSSL from source with CMake and links it
  statically. The crates ship source, not prebuilt libraries. A build needs
  CMake 3.22 or later, a C and C++ compiler, libclang, and `git`; on Windows,
  also the MSVC build tools and NASM. The BoringSSL crates are trimmed forks
  of Cloudflare's `boring` v5.2.0.
- BoringSSL is pinned to `ac39ea6`, the `boringssl_revision` in Chromium's
  DEPS at tag `154.0.8037.58`, and carries five patches. One restores the
  ClientHello padding extension that Safari sends and BoringSSL removed.
  BoringSSL's own `SSL_CTX_set_grease_sigalgs_enabled` sends the GREASE
  signature algorithm, and `SslContextBuilder::set_grease_sigalgs_enabled`
  wraps it.
- The build reads its settings from `LEYLINE_BSSL_*` variables, such as
  `LEYLINE_BSSL_PATH` and `LEYLINE_BSSL_SOURCE_PATH`. A `BORING_BSSL_*`
  value set for `boring-sys` does not reach Leyline.
- `leyline-quiche` is Cloudflare's `quiche` 0.30.0 linked against
  `leyline-bssl`. It includes the fix for every quiche security advisory
  published before 0.30.0, among them CVE-2025-4820, CVE-2025-4821,
  CVE-2025-7054, CVE-2026-11941, CVE-2026-12523, and CVE-2026-12707.

### API contract

- The API reference lists every
  public item, generated from the compiler. Within `0.1.x`, the list changes
  only by addition.
- Each public type has one path. `Browser`, `BrowserProfile`, `Platform`,
  `TlsTrustConfig`, and the other session types live at the crate root.
- Every URL the API returns is a `url::Url`, re-exported as `leyline::Url`:
  `Response::url`, `Response::redirect_chain`, `Error::url`, and
  `RedirectAttempt::url`.
- Every public type implements `Debug`.
- The BoringSSL `SslContextBuilder` behind `TlsContext` is outside semver. It
  needs `RUSTFLAGS="--cfg leyline_unstable_bssl"` or the `bench-internals`
  feature. Streaming needs no feature.

### Added

- An asynchronous `Session` API for HTTP/1.1, HTTP/2, and HTTP/3 on Tokio.
- Browser profiles for TLS, HTTP/2, HTTP/3, and request headers: Chrome 145
  to 154, Brave 146 and 154, Firefox 148 to 156, Safari 18, 26, and 27, Safari
  on iOS 17, 18, and 27, OkHttp on Android, and CFNetwork on iOS 18, iOS 27,
  and macOS 26, with Edge and Opera brand overlays. Values come from captures
  of signed vendor builds; the [profile reference](docs/guide/profiles.md)
  names the capture behind each.
- Header shapes per request kind (`profiles/headers.toml`): navigate, script,
  XHR, form, form navigation, same-site, and cross-origin. Redirects set
  `sec-fetch-site`, `Origin`, and `Referer` by the Fetch rules. `FetchSite`
  computes the `sec-fetch-site` value.
- HTTP/3 fingerprints: a QUIC ClientHello per profile, transport parameter
  plans with GREASE and order policy, connection ID lengths, HTTP/3 SETTINGS
  plans, the first Initial datagram size, and QUIC v2 with compatible version
  negotiation (RFC 9368, RFC 9369). The QPACK decoder supports the dynamic
  table.
- HTTP/3 stream resets carry the codes that Chrome sends:
  `H3_REQUEST_CANCELLED` for a cancelled request and
  `H3_GENERAL_PROTOCOL_ERROR` for a malformed response. An idle connection
  closes without a CONNECTION_CLOSE frame.
- An HTTP/3 request past the server's stream limit waits for stream credit
  instead of failing. When a response ends or is reset while the request body
  still uploads, Leyline resets the upload with `H3_REQUEST_CANCELLED`, so the
  server returns the stream. A request the server rejects after its GOAWAY is
  resent on a new connection, and a streamed response reset before its end
  fails the body stream instead of ending it early.
- `TlsProfile::key_shares`, a GREASE signature algorithm switch, and
  per-platform TCP profiles captured from each OS's own SYN.
- Cookies, proxy configuration, redirect policies, opt-in retries, streaming
  request and response bodies, and response decompression.
- `RetryPolicy::max_retry_after` caps the wait that a `Retry-After`
  header can request. A longer wait stops the retry and returns the
  response. By default there is no cap.
- `Response::read_until` decodes a compressed body and stops when a predicate
  holds or a byte limit is reached.
- `Session::preconnect` opens and pools an HTTP/2 connection before the
  first request, through the session proxy config.
- The pool sends an HTTP/2 PING before it reuses a connection idle for 10
  seconds. It replaces the connection if the PING is not acknowledged within
  2 seconds. `PoolConfig::h2_ping_after_idle` and
  `PoolConfig::h2_ping_timeout` change the thresholds.
- WebSocket connections through the session. `WebSocketBuilder::header`
  takes the same arguments as `RequestBuilder::header` and appends.
  `WsConnection::header` reads the handshake response headers. A `wss://`
  URL uses the `https` proxy rule, and a `ws://` URL uses the `http` rule.
  As in Chrome, the handshake fails when the response's
  `Sec-WebSocket-Protocol` names a subprotocol the client did not offer,
  appears twice, or is missing after the client offered one.
- Lifecycle tracing and a Tower `Service`, `LeylineService`, that wraps a
  session (feature `tower`).
- Opt-in fingerprint diagnostics derived from the configured profile and
  request (`SessionBuilder::audit`).
- `SocketConfig::tcp_user_timeout` applies on Linux and Android. On other
  systems, Leyline logs one warning per unsupported option per process.
- A [user guide](docs/README.md) and an API map.
- `[meta] capture` in each profile records its provenance: `browser`,
  `native` for an OS HTTP stack such as CFNetwork, `headless-shell`,
  `webview`, `emulator`, `inferred`, or `self-referential`. Every Chrome,
  Brave, and Firefox profile is a browser capture. `Browser::latest` and
  `Session::new()` select the newest captured Chrome, Chrome 154 in this
  release.
- `TimeoutConfig::connect` bounds plain `http://` connects. One request spends at
  most one connect timeout on an unreachable host.
- `TimeoutConfig::connect` also bounds the HTTP/3 handshake. A QUIC handshake
  that runs out of time is a `Kind::Connect` error, and `is_timeout()` is true.
- A proxy that answers CONNECT with 502, 503, or 504 fails with a retryable
  error. A retry policy with `RetryTrigger::ConnectionError`, such as
  `RetryPolicy::transient()`, tries again.
- `Session::with_proxy` keeps the shared connection pool, which is keyed by
  proxy. `Session::fresh_pool` takes a new pool, so the next request opens
  new connections.
- `Error::kind` returns a typed `Kind`. DNS, TCP, and proxy failures report
  `Kind::Connect` and `Kind::Proxy`, not `Kind::Tls`. `Error::is_retryable`
  holds the one retry rule that the retry policy also uses.
- When a pooled connection fails before the response, Leyline resends a
  buffered request on a new connection if the method is idempotent or the
  server did not process it (HTTP/2 `REFUSED_STREAM`, or an HTTP/3 request
  that was not sent). A streaming request body cannot be resent, so that
  request fails with `Kind::Body`.
- When the caller's request body stream returns an error, the request fails
  with `Kind::Body` and that error as its source, on HTTP/1.1, HTTP/2, and
  HTTP/3. The pool does not count the connection as dead, and a pooled
  HTTP/2 connection stays open for other requests.
- Request functions take any `IntoUrl` input. A URL that does not parse
  returns `Kind::Url` with its source error.
- `Response::text`, `bytes`, and `json` consume the response and return the
  body. `Response::headers` returns the `HeaderMap`, and
  `Response::error_for_status_ref` checks the status without a move.
- Configuration types use private fields with setters named after the field.
  A per-request timeout overrides the session timeouts one field at a time.
- `Jar::snapshot` copies a cookie jar, `Jar::extend_from` merges one jar into
  another, and `Jar::remove` deletes a cookie.
- Cookie jar methods take a parsed `&Url`, like the reqwest cookie store,
  and do not return a URL parse error.
- `Session::with_redirect` derives a session with another redirect policy and
  the same pool and cookies.
- `Session::with_identity` derives a session that presents another identity.
  The TLS profile, `User-Agent`, client hints, header order, and HTTP/2 and
  HTTP/3 settings switch together, on a new connection pool. An `Http3` or
  `Race` session returns `Kind::Config` for an identity with no HTTP/3
  profile.
- `Session::identity` returns the browser, platform, brand, and user agent
  that the session sends. A `user-agent` header set on the builder is that
  user agent.
- The `trace::Head` event carries the response headers.
- Repeated `Content-Encoding` fields combine in order, as one
  comma-separated list does, and every coding is decoded. A `deflate` body
  is read as zlib when its first two bytes are a valid zlib header for any
  window size, and as raw DEFLATE otherwise.
- `Alt-Svc` keeps HTTP/3 support for an origin until the longest `ma` of its
  `h3` entries, less the response's `Age`, ends on the wall clock (24 hours
  by default). An entry whose `ma` is not a number is ignored. `ma=0` on every
  matching entry, `clear` in any `Alt-Svc` field, or a new value with no `h3`
  alternative for the same authority removes it. Each field is parsed on
  its own, and the pool remembers at most 1024 origins.
- A cookie jar drops a domain when its last cookie is evicted or deleted, so
  a long session over many hosts keeps a bounded domain map.

### Security

- Release builds ignore `SSLKEYLOGFILE` and contain no code that reads it.
  Debug builds keep TLS key logging for development.
- `CompressionConfig::max_body_size` caps a buffered body on HTTP/1.1,
  HTTP/2, and HTTP/3, and the output of every decoder stage. A body over the
  cap fails with `Kind::Body` and is not retried. A `.stream()` body has no
  cap. A truncated compressed body is an error.
- `TlsTrustConfig::min_tls_version` sets a TLS version floor for every TCP
  handshake, including the one with an `https://` proxy. The handshake
  minimum is the higher of the profile's minimum and the floor.
- QPACK header sections are bounded by a local limit that does not depend on
  the peer's SETTINGS, and HTTP/2 PING, WINDOW_UPDATE, and empty CONTINUATION
  floods close the connection.
- An invalid proxy URL in `HTTPS_PROXY`, `HTTP_PROXY`, or `ALL_PROXY` never
  falls back to a direct connection. `SessionBuilder::build` returns a
  `Kind::Config` error that names the variable, and a `Session::new` session
  fails each request with `Kind::Proxy`.
- A plain-HTTP origin cannot shadow a Secure cookie (RFC 6265bis), and
  `ProxyUrl` and error messages redact credentials and query strings.
- `Debug` output never prints a password, token, cookie value, or query
  value. `Response`, `DigestAuth`, `Cookie`, `RedirectAttempt`, the request
  and WebSocket builders, the trace events, and the
  `leyline::trace` log mask them, including a proxy URL written without a
  scheme.
  `Session::proxy_url` returns a `ProxyUrl`, whose `Display` hides the
  password.
- Certificate verification through pins, custom roots on macOS, and HTTP/3
  to an IP address checks that the leaf certificate is issued for TLS
  servers, as the default verifier does.
- A redirect to another origin drops a caller-set `Host` header, as it drops
  `Authorization`, `Proxy-Authorization`, and `Cookie`.
- The HPACK decoder rejects a dynamic table size update that follows a
  header field, or a third update in one header block (RFC 7541 section 4.2),
  as Chrome's decoder does.
- A cookie lives at most 400 days (RFC 6265bis). A longer `Max-Age` or
  `Expires`, an `Expires` date past the platform clock's range, and an expiry
  loaded through serde are cut to 400 days.
- A `TimeoutConfig::total` of `Duration::MAX` sets no deadline, and a
  `Retry-After` date past the platform clock's range is ignored. Neither
  panics.
- `digest_auth` answers a Digest challenge on the request that received it,
  with that request's method and URL, and prefers a challenge it can answer.
  A later same-origin redirect step carries a fresh `Authorization` for its
  own method and URL. A `POST` redirected by a 303 is not sent again, and a
  challenge from an origin that a redirect reached is not answered.
- Cookie `SameSite` rules use the `sec-fetch-site` value the request sends,
  which compares schemes. A cross-site request withholds `Strict` cookies and
  sends `Lax` cookies only on a top-level navigation
  (`sec-fetch-dest: document`) with a safe method. Firefox profiles also
  treat a request as cross-site when its redirect chain crosses sites, as
  Firefox does; Chrome judges the final target only.
- A session `Referer` that is an absolute URL counts as the initiator when
  the request sets no `Referer`. The `Origin` header names the initiator's
  origin.
