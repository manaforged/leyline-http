# Throughput

Start with one shared multi-threaded Tokio runtime and one cloned `Session`.
When a single process needs maximum throughput or lowest tail latency, choose
between the three layouts below:

| Layout | Entry point | Best for | v0.3.0 loopback benchmark (`BENCHMARKS.md`) |
| --- | --- | --- | --- |
| Default async | `Session::builder().build()?` on multi-threaded Tokio | Most apps, Axum/Tonic services, single-origin HTTP/2 | 1.44M req/s (8 H2 conns × 256 streams) |
| Per-core async | `SessionBuilder::run_per_core(\|s\| ...)` | Standalone high-rate workers, lowest open-loop p99 latency, high-concurrency H1 | 921k req/s (64 concurrent H1 conns); 28 µs p99 H1 (20k/s), 78 µs p99 H2 (50k/s) |
| Blocking per thread | `SessionBuilder::build_blocking()?` | Sync threads, low-concurrency direct H1 | 423k req/s (8 concurrent H1 conns) |

In an Axum or Tonic service, use Default async: keep one cloned `Session` in
your state. Use `run_per_core` only for standalone worker processes.

## One runtime per core

`SessionBuilder::run_per_core` starts one single-threaded runtime per allowed
CPU core (sizing via `std::thread::available_parallelism()`, and on Linux
pinning each worker thread to a distinct CPU via `sched_setaffinity` when the
worker count matches the allowed CPU set),
runs your closure with a core-local `Session`, and returns each core's result.
Use `SessionBuilder::run_per_core_with(workers, work)` to cap the worker count
explicitly (for example, in a containerized pod); passing `0` returns
`Kind::Config`.
It blocks the calling thread until every worker finishes, so call it from `main`
or a plain thread rather than async code.

| State under `run_per_core` | Scope |
| --- | --- |
| Cookie jar, HTTP cache, bearer token, HSTS store, `host_limits`, proxy pool, `Retry::budget`, `Trace`/`Metrics`, Digest nonces | Shared across all cores |
| Connection pool (`max_connections`, `max_connections_per_host`), `Session::stats()` pool counts, `shutdown()` | Per core (connections never cross runtimes; divide `max_connections_per_host` by core count if you want a fixed aggregate socket cap) |

```rust,no_run
use leyline::Session;

fn main() -> leyline::Result<()> {
    let pages = Session::builder().run_per_core(|session| async move {
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..64 {
            let session = session.clone();
            tasks.spawn(async move {
                session.get("https://example.com/").bytes().await
            });
        }
        let mut done = 0;
        while let Some(page) = tasks.join_next().await {
            page.expect("request task panicked")?;
            done += 1;
        }
        leyline::Result::Ok(done)
    })?;
    let total: usize = pages.into_iter().collect::<leyline::Result<Vec<_>>>()?.into_iter().sum();
    println!("{total} pages");
    Ok(())
}
```

The closure's future does not need to be `Send`. Each request runs on one
thread, so no wake-up crosses threads. That is where the lower p99 in the
table above comes from. See
[BENCHMARKS.md](https://github.com/manaforged/leyline-http/blob/main/BENCHMARKS.md)
for the method.

The gain requires at least as many connections as cores. A workload that sends
everything over one HTTP/2 connection runs faster on a shared runtime.

## Check for I/O more often on a shared runtime

`event_interval` sets how many scheduler ticks a Tokio worker runs before it
checks for I/O. The default is 61. With many requests in flight, lowering it to 4 makes
busy workers check epoll or kqueue more often, so responses wait less in the
kernel. Build the runtime yourself instead of using `#[tokio::main]`:

```rust,no_run
let runtime = tokio::runtime::Builder::new_multi_thread()
    .enable_all()
    .event_interval(4)
    .build()?;
# Ok::<(), std::io::Error>(())
```

The gain depends on the workload and costs slightly more CPU per request.
Measure it on your own traffic. Keep the default for low-concurrency or
sequential traffic.

## Manual per-thread runtimes

If you spawn your own single-threaded runtimes instead of using `run_per_core`,
build one `Session` inside each runtime rather than sharing a `Session` across
runtimes (HTTP/2 connection drivers stay on the runtime that opened them, so
sharing across runtimes reintroduces cross-thread wakeups).

Unlike `run_per_core`, completely separate `Session` instances share nothing:

- Divide per-host pool limits and `host_limits` by your core count to keep the same aggregate cap.
- Cookies, the HTTP cache, and HSTS stay local to each session. To seed each thread with the same cookies and identity, save once with `Session::save(path)` and load in each thread with `Session::load(path)`.

## Choose an allocator for sustained load

Leyline does not set a global allocator. The load tests in
[QUALIFICATION.md](https://github.com/manaforged/leyline-http/blob/main/QUALIFICATION.md)
run with jemalloc in the client. To do the same, set it in your binary crate,
for example with `tikv-jemallocator`:

```rust,ignore
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
```

## Low-latency tuning

For latency-sensitive workloads (trading gateways, real-time APIs, or low-p99 workers), combine these built-in options:

- **Pin DNS off the hot path:** pass `SessionBuilder::resolve(host, addrs)` so requests never stall on a resolver lookup.
- **Pre-warm connections:** call `session.preconnect(url).await?` at startup so the TCP and TLS handshakes finish before the first request fires.
- **Tune sockets:** enable `tcp_nodelay(true)`, `tcp_user_timeout(Duration::from_secs(5))`, and on Linux `tcp_quickack(true)` (re-armed per drained read batch) and `tcp_busy_poll(Duration::from_micros(50))` (see [Network and proxies](network.md#socket-options) for kernel privilege details).
- **Keep connections warm on Linux:** set `net.ipv4.tcp_slow_start_after_idle = 0` via `sysctl` so quiet periods do not collapse the TCP congestion window on multi-packet bursts (>14 KB).
