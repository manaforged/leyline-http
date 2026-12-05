# Security

## Reporting a vulnerability

Report vulnerabilities privately through
[GitHub security advisories](https://github.com/manaforged/leyline-http/security/advisories/new).
Do not open a public issue for a vulnerability.

You will get an acknowledgement within 7 days of your report.

For a high or critical issue, the target is a fix or a mitigation within 30
days of the acknowledgement. The fix ships as a patch release. Its
[CHANGELOG.md](CHANGELOG.md) entry has a `### Security` line that describes
the issue and credits the reporter, unless you ask otherwise.

One maintainer reviews reports. If a fix will miss the 30-day target, the
maintainer tells you the new date in the advisory thread.

## Supported versions

Security fixes go to the latest 0.3.x release.

## Scope

- The `leyline-http` crate and the crates it bundles: `leyline-bssl`,
  `leyline-bssl-sys`, `leyline-bssl-tokio`, and `leyline-quiche`.

## Out of scope

- Detection of the client by a remote site. Leyline mimics browsers on the
  wire, but a site that can tell the difference is not a security defect.
- A session file from an untrusted source. A file that `Session::load` reads
  sets the cookies, TLS session tickets, and proxy of the session, so whoever
  writes it controls the session.

## Bundled BoringSSL, TLS 1.3 record layer, and quiche

`leyline-bssl-sys` builds BoringSSL from source, pinned to the
`boringssl_revision` in a Chrome stable release's DEPS. See
[`crates/leyline-bssl-sys/PROVENANCE.md`](crates/leyline-bssl-sys/PROVENANCE.md)
for the commit, the carried patches, and the build notes. Security reports
affecting the bundled BoringSSL or quiche forks are in scope and will be
patched or updated in a release.

After the BoringSSL TLS 1.3 handshake, `0007-leyline-record-takeover.patch`
exports the negotiated traffic secrets to a Rust TLS 1.3 record layer
(`crates/leyline-bssl/src/records.rs`) for zero-copy `open_into` decryption,
KeyUpdate handling, and optional Linux kTLS (`SOL_TLS`) offload. That record
layer is covered by unit and integration tests (including live 35-rotation
KeyUpdate tests on Linux) and the `tls_records` fuzz target
(`fuzz/fuzz_targets/tls_records.rs`), not yet by Kani proofs.

A scheduled and maintainer-dispatched workflow (`release-watch.yml`) checks the forked crates and the pinned BoringSSL revision against upstream security advisories. It also lists each OpenSSL advisory published since the `since` date in `crates/leyline-bssl-sys/Cargo.toml`, because BoringSSL shares code with OpenSSL, and opens an issue for each one not yet reviewed. The reviewed advisories and their outcome are in `crates/leyline-bssl-sys/Cargo.toml`. `PROVENANCE.md` records the pinned revision and the carried patches.
