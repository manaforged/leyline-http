#!/usr/bin/env bash
set -euo pipefail

ROOT=${1:-$(cd "$(dirname "$0")/../.." && pwd)}
(
  cd "$ROOT" && {
    find crates benches/comparison/leyline-client/src -type f -not -path '*/target/*' -not -path '*/deps/boringssl/*'
    echo Cargo.lock
    echo benches/comparison/harness.rs
    echo benches/comparison/leyline-client/Cargo.toml
    echo benches/comparison/leyline-client/Cargo.lock
  } | LC_ALL=C sort | tr '\n' '\0' | xargs -0 cat | sha256sum | cut -d' ' -f1
)
