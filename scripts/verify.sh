#!/usr/bin/env bash
set -euo pipefail

full=0
fuzz=0
fuzz_seconds=300
only=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --quick) shift ;;
        --full) full=1; shift ;;
        --only) only="${2:?--only needs a comma-separated gate list}"; shift 2 ;;
        --fuzz)
            full=1
            fuzz=1
            shift
            if [[ "${1:-}" =~ ^[0-9]+$ ]]; then
                fuzz_seconds="$1"
                shift
            fi
            ;;
        *) echo "unknown flag: $1" >&2; exit 2 ;;
    esac
done

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_root"
if [[ -n "${USERPROFILE:-}" ]] && command -v cygpath >/dev/null 2>&1; then
    export PATH="$(cygpath "$USERPROFILE")/.cargo/bin:$PATH"
fi
if ! command -v cargo >/dev/null 2>&1 && command -v cargo.exe >/dev/null 2>&1; then
    cargo() { cargo.exe "$@"; }
fi
target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"

step() { printf '\n\033[1;34m== %s ==\033[0m\n' "$*"; }
ok()   { printf '\033[1;32m✓ %s\033[0m\n'  "$*"; }
fail() { printf '\033[1;31m✗ %s\033[0m\n'  "$*" >&2; exit 1; }

msrv="$(awk -F'"' '/^rust-version *= *"/{print $2; exit}' Cargo.toml)"

package_stage=""
package_root=""
cleanup() {
    [[ -z "${package_stage:-}" ]] || rm -rf "$package_stage"
    [[ -z "${package_root:-}" ]] || rm -rf "$package_root"
}
trap cleanup EXIT

ensure_toolchain() {
    rustup toolchain list | grep -q "^$1" || rustup toolchain install "$1" --profile minimal \
        || fail "could not install Rust $1"
}

ensure_msrv() {
    [[ -n "$msrv" ]] || return 0
    ensure_toolchain "$msrv"
}

g_msrv() {
    step "rust toolchain"
    rustc --version
    cargo --version
    if [[ -n "$msrv" ]]; then
        echo "workspace MSRV pinned to: $msrv"
        ensure_msrv
        cargo +"$msrv" --version || fail "Rust $msrv is required; install it with rustup toolchain install $msrv"
    fi

    step "cargo +$msrv check --workspace --features leyline-http/full"
    cargo +"$msrv" check --workspace --locked --features leyline-http/full || fail "MSRV cargo check failed"
    ok "MSRV compile sanity"
}

stage_workspace() {
    [[ -z "$package_stage" ]] || return 0
    [[ -z "$(git status --porcelain --untracked-files=no)" ]] \
        || fail "the tree has uncommitted changes; packages build from HEAD"
    package_stage="$(mktemp -d)"
    git archive --format=tar HEAD | tar -xf - -C "$package_stage"
    git submodule foreach --quiet --recursive \
        "git archive --format=tar --prefix=\"\$displaypath/\" HEAD | tar -xf - -C \"$package_stage\"" \
        || fail "failed to stage the submodules"
    python3 - "$package_stage" <<'PY'
import pathlib, re, sys

stage = pathlib.Path(sys.argv[1])
root_toml = stage / "Cargo.toml"
text = root_toml.read_text()
anchor = '    "crates/leyline",\n'
members = [
    "crates/leyline-bssl-sys",
    "crates/leyline-bssl",
    "crates/leyline-bssl-tokio",
]
added = "".join(f'    "{m}",\n' for m in members)
if anchor not in text:
    raise SystemExit("workspace member anchor is missing")
text = text.replace(anchor, anchor + added, 1)
excluded = (
    "\nexclude = [\n"
    '    "crates/leyline-bssl-sys",\n'
    '    "crates/leyline-bssl",\n'
    '    "crates/leyline-bssl-tokio",\n'
    "]\n"
)
if excluded not in text:
    raise SystemExit("BoringSSL workspace exclusion block is missing")
root_toml.write_text(text.replace(excluded, "\n", 1))
for m in members:
    p = stage / m / "Cargo.toml"
    s = p.read_text()
    updated = re.sub(r"\n\[workspace\]\s*$", "\n", s)
    if updated == s:
        raise SystemExit(f"{m} does not declare its standalone workspace")
    p.write_text(updated)
PY
}

g_package() {
    step "cargo package (publishable Rust crates)"
    ensure_msrv
    stage_workspace
    rm -rf "$target_dir/package"
    CARGO_TARGET_DIR="$target_dir" cargo package \
        --manifest-path "$package_stage/Cargo.toml" \
        --workspace \
        --no-verify \
        || fail "cargo package failed"
    local archive
    for archive in "$target_dir"/package/*.crate; do
        (( $(wc -c <"$archive") <= MAX_CRATE_BYTES )) \
            || fail "$(basename "$archive") is over the crates.io limit of $MAX_CRATE_BYTES bytes"
    done
    ok "publishable crates packaged"

    step "packaged leyline consumer smoke check"
    package_root="$(mktemp -d)"
    for archive in "$target_dir"/package/*.crate; do
        tar -xzf "$archive" -C "$package_root"
    done
    package_path() { find "$package_root" -maxdepth 1 -type d -name "$1-[0-9]*" -print -quit; }
    leyline_package="$(package_path leyline-http)"
    bssl_sys_package="$(package_path leyline-bssl-sys)"
    bssl_package="$(package_path leyline-bssl)"
    bssl_tokio_package="$(package_path leyline-bssl-tokio)"
    quiche_package="$(package_path leyline-quiche)"
    [[ -n "$leyline_package" && -n "$bssl_sys_package" && -n "$bssl_package" \
        && -n "$bssl_tokio_package" && -n "$quiche_package" ]] \
        || fail "packaged crate archive is missing"
    mkdir -p "$package_root/consumer/src"
    printf 'fn main() {}\n' >"$package_root/consumer/src/main.rs"
    local smoke_set smoke_spec smoke_failed=()
    for smoke_set in none default full; do
        case "$smoke_set" in
            none) smoke_spec='default-features = false' ;;
            default) smoke_spec='default-features = true' ;;
            full) smoke_spec='default-features = false, features = ["full"]' ;;
        esac
        cat >"$package_root/consumer/Cargo.toml" <<EOF
[package]
name = "leyline-package-smoke"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
leyline-http = { path = "$leyline_package", $smoke_spec }

[patch.crates-io]
leyline-bssl-sys = { path = "$bssl_sys_package" }
leyline-bssl = { path = "$bssl_package" }
leyline-bssl-tokio = { path = "$bssl_tokio_package" }
leyline-quiche = { path = "$quiche_package" }
EOF
        printf '  consumer [%s]\n' "$smoke_set"
        cargo +"$msrv" check --manifest-path "$package_root/consumer/Cargo.toml" \
            || smoke_failed+=("$smoke_set")
    done
    (( ${#smoke_failed[@]} == 0 )) \
        || fail "packaged leyline consumer smoke check failed for: ${smoke_failed[*]}"
    ok "packaged leyline consumer smoke check"
}

g_fmt() {
    step "cargo fmt --all --check"
    cargo fmt --all -- --check || fail "rustfmt found formatting issues"
    ok "format clean"
}

g_clippy() {
    step "cargo clippy (workspace, excluding vendored leyline-quiche, --no-deps)"
    cargo clippy \
        --workspace \
        --exclude leyline-quiche \
        --all-targets --no-deps \
        -- -D warnings \
        || fail "clippy produced warnings"
    ok "clippy clean"
}

g_features() {
    step "feature matrix (clippy -p leyline-http per feature set)"
    scripts/feature-matrix.sh || fail "a feature set fails to build or lint"
    ok "feature matrix clean"
}

g_doc() {
    step "rustdoc as docs.rs runs it (DOCS_RS=1, feature full)"
    DOCS_RS=1 RUSTDOCFLAGS="-D warnings" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/docs-rs" cargo doc \
        --no-deps \
        --features leyline-http/full \
        -p leyline-http -p leyline-bssl -p leyline-bssl-tokio -p leyline-bssl-sys \
        || fail "rustdoc fails under docs.rs conditions"
    ok "docs.rs build clean"
}

g_book() {
    step "mdbook"
    mdbook build docs >/dev/null || fail "mdbook build docs"
    ok "book builds"
}

g_links() {
    step "lychee --offline (README, docs, crate pages)"
    command -v lychee >/dev/null || fail "lychee not found (cargo install --locked lychee)"
    lychee --offline --no-progress --exclude-path docs/theme README.md CHANGELOG.md UPGRADE.md CONTRIBUTING.md SECURITY.md \
        BENCHMARKS.md AGENTS.md docs crates/leyline/docs || fail "broken links"
    ok "links resolve"
}

g_test() {
    local nofile
    nofile="$(ulimit -n 2>/dev/null || true)"
    if [[ "$nofile" =~ ^[0-9]+$ ]] && (( nofile < 4096 )); then
        ulimit -n 10240 2>/dev/null || ulimit -n 4096 2>/dev/null || true
    fi
    step "cargo test --workspace"
    cargo test --workspace --locked \
        --features leyline-http/full,leyline-http/bench-internals || fail "tests failed"
    ok "tests pass"
}

g_live() {
    step "cargo test -p leyline-http --features bench-internals --test it tls_peet:: --release -- --ignored"
    cargo test -p leyline-http --features bench-internals --test it tls_peet:: --release -- --ignored || fail "live tls_peet tests failed"
    ok "live tls_peet pass"

    step "cargo test -p leyline-http --features bench-internals --test it smoke:: -- --ignored --nocapture"
    cargo test -p leyline-http --features bench-internals --test it smoke:: -- --ignored --nocapture || fail "smoke suite failed"
    ok "smoke pass"
}

g_deny() {
    step "cargo deny --all-features check"
    command -v cargo-deny >/dev/null || fail "cargo-deny not installed: cargo install --locked cargo-deny"
    cargo deny --all-features check || fail "cargo-deny found issues"
    ok "cargo-deny clean"
}

g_kani() {
    step "cargo kani: H1 framing, response state, ASCII/host utils, HPACK, HTTP/2 frames/flow, cookies, downloads, and DNS wire proofs"
    command -v cargo-kani >/dev/null || fail "cargo-kani not installed: cargo install --locked kani-verifier && cargo kani setup"
    (cd crates/leyline && cargo kani --no-default-features --lib -Z stubbing -Z unstable-options --harness-timeout 30s --jobs --output-format terse) \
        || fail "cargo kani failed"
    ok "Kani proofs verified"
}

g_benches() {
    step "benches compile (sub-workspace)"
    ( cd benches && cargo bench --no-run ) || fail "benches fail to compile"
    ok "benches compile"
}

FUZZ_TARGETS=($(sed -n 's/^name = "\(.*\)"$/\1/p' fuzz/Cargo.toml 2>/dev/null | grep -v '^leyline-fuzz$'))

fuzz_run() {
    local host
    host="$(rustc -vV | sed -n 's/^host: //p')"
    ( cd fuzz && cargo +nightly fuzz run --target "$host" "$@" )
}

g_fuzz_timed() {
    step "fuzz (time-bounded, ${fuzz_seconds}s per target)"
    command -v cargo-fuzz >/dev/null || fail "cargo-fuzz not installed: cargo install --locked cargo-fuzz"
    for target in "${FUZZ_TARGETS[@]}"; do
        echo "  fuzzing $target for ${fuzz_seconds}s ..."
        fuzz_run "$target" -- -max_total_time="$fuzz_seconds" </dev/null \
            || fail "fuzz run found a crash on $target; inspect fuzz/artifacts/"
    done
    ok "fuzz time-bounded runs clean"
}

MAX_CRATE_BYTES=10485760
CRATES_INDEX=https://index.crates.io
PUBLISH_INDEX_WAIT=900
SUBCRATE_MANIFESTS=(
    crates/leyline-bssl-sys/Cargo.toml
    crates/leyline-bssl/Cargo.toml
    crates/leyline-bssl-tokio/Cargo.toml
)
PUBLISHED_MANIFESTS=(crates/leyline/Cargo.toml crates/leyline-quiche/Cargo.toml "${SUBCRATE_MANIFESTS[@]}")
PIN_MANIFESTS=(Cargo.toml "${PUBLISHED_MANIFESTS[@]}")

g_subcrates() {
    for manifest in "${SUBCRATE_MANIFESTS[@]}"; do
        step "cargo test --manifest-path $manifest"
        cargo test --manifest-path "$manifest" || fail "tests failed in $manifest"
    done
    ok "sub-workspace crates clean"
}

g_asan() {
    local host asan_opts="${ASAN_OPTIONS:-}"
    host="$(rustc -vV | sed -n 's/^host: //p')"
    if [[ "$(uname -s)" == Linux && -z "$asan_opts" ]]; then
        asan_opts="detect_leaks=1"
    fi
    for manifest in crates/leyline-bssl/Cargo.toml crates/leyline-bssl-tokio/Cargo.toml; do
        step "AddressSanitizer ($manifest)"
        ASAN_OPTIONS="$asan_opts" RUSTFLAGS="-Zsanitizer=address" cargo +nightly test \
            --manifest-path "$manifest" \
            --lib \
            --target "$host" \
            || fail "ASan failed in $manifest"
    done
    ok "ASan clean"
}

g_mutants() {
    command -v cargo-mutants >/dev/null || fail "cargo-mutants not installed: cargo install --locked cargo-mutants"
    local base="${MUTANTS_BASE:-origin/main}"
    local diff_file subcrate
    diff_file="$(mktemp)"
    step "cargo mutants --in-diff (base: $base)"
    git diff "$base"..HEAD -- crates/leyline >"$diff_file"
    if [[ -s "$diff_file" ]]; then
        cargo mutants -p leyline-http --in-diff "$diff_file" -- --features full,bench-internals \
            || { rm -f "$diff_file"; fail "cargo mutants found surviving mutants in leyline-http"; }
    fi
    for subcrate in crates/leyline-bssl crates/leyline-bssl-tokio; do
        git diff "$base"..HEAD --relative="$subcrate" -- "$subcrate" >"$diff_file"
        if [[ -s "$diff_file" ]]; then
            (cd "$subcrate" && cargo mutants --in-diff "$diff_file" -- --lib) \
                || { rm -f "$diff_file"; fail "cargo mutants found surviving mutants in $subcrate"; }
        fi
    done
    rm -f "$diff_file"
    ok "diff mutants caught"
}

g_release() {
    step "release qualification (tag, manifests, changelog)"
    local tag="${GITHUB_REF_NAME:-}"
    [[ -n "$tag" ]] || fail "GITHUB_REF_NAME is unset; set it to the release tag (v<semver>)"
    [[ "$tag" =~ ^v([0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?)$ ]] \
        || fail "tag $tag is not v<semver>"
    local version="${BASH_REMATCH[1]}"
    local workspace_version
    workspace_version="$(awk -F'"' '/^\[/{section=$0} section=="[workspace.package]" && /^version *= *"/{print $2; exit}' Cargo.toml)"
    [[ "$workspace_version" == "$version" ]] \
        || fail "tag $tag does not match [workspace.package] version $workspace_version"
    local manifest pin crate_version
    for manifest in "${PUBLISHED_MANIFESTS[@]}"; do
        crate_version="$(awk -F'"' '/^\[/{section=$0} section=="[package]" && /^version\.workspace *= *true/{print "workspace"; exit} section=="[package]" && /^version *= *"/{print $2; exit}' "$manifest")"
        [[ "$crate_version" == workspace ]] && crate_version="$workspace_version"
        [[ "$crate_version" == "$version" ]] \
            || fail "$manifest is version ${crate_version:-unset}, expected $version"
    done
    for manifest in "${PIN_MANIFESTS[@]}"; do
        while read -r pin; do
            [[ "$pin" == "$version" ]] \
                || fail "$manifest pins a leyline crate to =$pin, expected =$version"
        done < <(grep -E '^leyline-[a-z-]+ *= *\{.*version *= *"=' "$manifest" \
            | sed -E 's/.*version *= *"=([^"]+)".*/\1/')
    done
    grep -qE "^## ${version//./\\.} - [0-9]{4}-[0-9]{2}-[0-9]{2}$" CHANGELOG.md \
        || fail "CHANGELOG.md has no '## $version - YYYY-MM-DD' heading"
    git fetch --quiet origin main 2>/dev/null || true
    git rev-parse --quiet --verify origin/main >/dev/null || fail "origin/main is unknown; fetch it before qualifying a release"
    git merge-base --is-ancestor HEAD origin/main || fail "tag $tag is on a commit that is not on main"
    mkdir -p "$target_dir"
    local repo_url prev_tag anchor
    repo_url="$(awk -F'"' '/^\[/{section=$0} section=="[workspace.package]" && /^repository *= *"/{print $2; exit}' Cargo.toml)"
    prev_tag="$(git tag --merged "$tag" --list 'v*' --sort=-v:refname | awk -v cur="$tag" '$0 != cur {print; exit}')"
    anchor="$(awk -v head="## $version " 'index($0, head) == 1 {sub(/^## /, ""); gsub(/[^A-Za-z0-9 -]/, ""); gsub(/ /, "-"); print tolower($0); exit}' CHANGELOG.md)"
    python3 - "$version" "$tag" "$repo_url" "$prev_tag" "$anchor" "$target_dir/release-notes.md" <<'PY'
import pathlib, re, sys

version, tag, repo_url, prev_tag, anchor, out_path = sys.argv[1:]
lines = pathlib.Path("CHANGELOG.md").read_text(encoding="utf-8").splitlines()
section = []
on = False
prefix = f"## {version} "
for line in lines:
    if line.startswith(prefix):
        on = True
        continue
    if on and line.startswith("## "):
        break
    if on:
        section.append(line)
body = "\n".join(section).strip()
base = f"{repo_url.rstrip('/')}/blob/{tag}/"
body = re.sub(
    r"(\[[^\]]+\]\()((?!https?://|mailto:|#)[^)]+)(\))",
    lambda m: f"{m.group(1)}{base}{m.group(2).lstrip('./')}{m.group(3)}",
    body,
)
leftover = re.findall(r"\[[^\]]+\]\((?!https?://|mailto:|#)([^)]+)\)", body)
if leftover:
    raise SystemExit(f"release notes still contain relative links: {leftover}")
footer = f"**Full changelog**: [CHANGELOG.md]({base}CHANGELOG.md#{anchor})"
if prev_tag:
    footer += f" · **Diff**: [{prev_tag}...{tag}]({repo_url.rstrip('/')}/compare/{prev_tag}...{tag})"
pathlib.Path(out_path).write_text(f"{body}\n\n{footer}\n", encoding="utf-8")
PY
    ok "release $tag qualified"
}

published_on_crates_io() {
    local name="$1" version="$2" path
    case ${#name} in
        1) path="1/$name" ;;
        2) path="2/$name" ;;
        3) path="3/${name:0:1}/$name" ;;
        *) path="${name:0:2}/${name:2:2}/$name" ;;
    esac
    curl -fsS "$CRATES_INDEX/$path" 2>/dev/null | grep -q "\"vers\":\"$version\""
}

g_publish() {
    step "cargo publish (every publishable crate not yet on crates.io, in dependency order)"
    [[ -n "${CARGO_REGISTRY_TOKEN:-}" ]] || fail "CARGO_REGISTRY_TOKEN is unset; publish runs from the release workflow"
    stage_workspace
    local name version pending=() excluded=()
    while read -r name version; do
        if published_on_crates_io "$name" "$version"; then
            excluded+=(--exclude "$name")
        else
            pending+=("$name")
        fi
    done < <(cargo metadata --manifest-path "$package_stage/Cargo.toml" --no-deps --format-version 1 \
        | python3 -c 'import json, sys; [print(p["name"], p["version"]) for p in json.load(sys.stdin)["packages"] if p.get("publish") != []]')
    if (( ${#pending[@]} == 0 )); then
        ok "every crate is already on crates.io"
        return 0
    fi
    echo "  publishing: ${pending[*]}"
    rm -rf "$target_dir/package"
    CARGO_TARGET_DIR="$target_dir" cargo package --manifest-path "$package_stage/Cargo.toml" --workspace --no-verify "${excluded[@]}" \
        || fail "cargo package failed; nothing was uploaded"
    if [[ -n "${RELEASE_PACKAGES:-}" ]]; then
        local archive
        for archive in "$target_dir"/package/*.crate; do
            cmp -s "$archive" "$RELEASE_PACKAGES/$(basename "$archive")" \
                || fail "$(basename "$archive") differs from the package the release job tested; nothing was uploaded"
        done
    fi
    CARGO_TARGET_DIR="$target_dir" cargo publish --manifest-path "$package_stage/Cargo.toml" --workspace --no-verify "${excluded[@]}" \
        || fail "cargo publish failed; re-running the publish job publishes only the crates not yet on crates.io"
    ok "crates published"
}

gate_order=(
    fmt clippy features doc book links msrv test deny benches
    subcrates package kani asan mutants live release publish fuzz-timed
)
quick_gates=(fmt clippy doc)
full_gates=(fmt clippy features doc book links msrv test deny benches subcrates package)

if [[ -n "$only" ]]; then
    IFS=',' read -ra want <<<"$only"
    for g in "${want[@]}"; do
        [[ " ${gate_order[*]} " == *" $g "* ]] \
            || { echo "unknown gate: $g (gates: ${gate_order[*]})" >&2; exit 2; }
    done
elif [[ $full -eq 1 ]]; then
    want=("${full_gates[@]}")
else
    want=("${quick_gates[@]}")
fi
[[ $fuzz -eq 1 ]] && want+=(fuzz-timed)

for g in "${gate_order[@]}"; do
    if [[ " ${want[*]} " == *" $g "* ]]; then
        "g_${g//-/_}"
    fi
done

printf '\n\033[1;32mAll verify gates passed.\033[0m\n'
