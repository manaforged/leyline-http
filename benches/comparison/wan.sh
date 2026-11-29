#!/usr/bin/env bash
set -euo pipefail

# Real-world WAN impairment benchmark suite (Linux only, isolated network namespace):
# - Emulates 20 ms RTT (10 ms each way on loopback) and ~1% round-trip packet loss (0.5% each way)
#   with 2 ms jitter via `tc netem` inside a dedicated network namespace so host `lo` is untouched.
# - Dynamic per-response headers + 8 KiB payloads, apples-to-apples default Session API.

C=$(cd "$(dirname "$0")" && pwd)
cd "$C"

if [ "$(uname -s)" != "Linux" ]; then
  echo "wan.sh requires Linux with ip netns and tc netem" >&2
  exit 1
fi

TAG_PREFIX=${TAG_PREFIX:-$(date -u +%F)-wan}
ROUNDS=${ROUNDS:-3}
BUILD=${BUILD:-1}
DELAY=${DELAY:-10ms}
JITTER=${JITTER:-2ms}
LOSS=${LOSS:-0.5%}
NETEM_LIMIT=${NETEM_LIMIT:-10000}

if [ -z "${CMP_CA:-}" ] && [ -f "$C/pki/ca.der" ]; then
  export CMP_CA=$C/pki/ca.der CMP_CERT=$C/pki/server.der CMP_KEY=$C/pki/server-key.der
fi

if [ "$BUILD" = "1" ]; then
  echo "=== Building comparison binaries outside netns ==="
  mkdir -p "$C/bin"
  (cd "$C/.." && cargo build --release -q --example origin && cp target/release/examples/origin "$C/bin/server")
  (cd "$C/leyline-client" && cargo build --release -q && cp target/release/leyline-cmp-client "$C/bin/leyline")
  (cd "$C/../.." && { find crates -type f -not -path '*/target/*' -not -path '*/deps/boringssl/*'; echo Cargo.lock; echo benches/comparison/leyline-client/Cargo.toml; echo benches/comparison/leyline-client/Cargo.lock; } | LC_ALL=C sort | tr '\n' '\0' | xargs -0 cat | sha256sum | cut -d' ' -f1 > "$C/bin/leyline.source_hash")
  (cd "$C/reqwest-client" && cargo build --release -q && cp target/release/reqwest-cmp-client "$C/bin/reqwest")
  (cd "$C/h2-client" && cargo build --release -q && cp target/release/h2-cmp-client "$C/bin/h2")
  (cd "$C/hyper-client" && cargo build --release -q && cp target/release/hyper-cmp-client "$C/bin/hyper")
  (cd "$C/pingora-client" && cargo build --release -q && cp target/release/pingora-cmp-client "$C/bin/pingora")
  (cd "$C/go" && go build -o "$C/bin/fasthttp" ./fasthttp)
fi

NS="leyline-wan-$$"
cleanup() {
  sudo -n ip netns del "$NS" 2>/dev/null || true
}
trap cleanup EXIT

sudo -n ip netns add "$NS"
sudo -n ip netns exec "$NS" ip link set lo up
sudo -n ip netns exec "$NS" tc qdisc add dev lo root netem \
  limit "$NETEM_LIMIT" delay "$DELAY" "$JITTER" distribution normal loss "$LOSS"
echo "=== netns $NS qdisc ==="
sudo -n ip netns exec "$NS" tc qdisc show dev lo

run_in_ns() {
  local extra_env=("SERVER_NETNS=$NS")
  local var
  for var in CMP_CA CMP_CERT CMP_KEY CMP_KTLS CMP_TLS TIMEOUT SERVER_CPUS CLIENT_CPUS IDLE_GATE STOP_REF; do
    [ -n "${!var:-}" ] && extra_env+=("${var}=${!var}")
  done
  sudo -n ip netns exec "$NS" sudo -u "$(id -un)" \
    env "PATH=$PATH" "HOME=$HOME" "${extra_env[@]}" \
    "$@"
}

echo "=== 1. WAN (20ms RTT, ~1% RT loss) Dynamic-header 8 KiB API (HTTP/2 8x256) ==="
run_in_ns env CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 BUILD=0 ROUNDS="$ROUNDS" PROFILE=bare PROTO=h2 \
  CELLS="wan20m:8:256:8000" LIBS="${LIBS_H2:-leyline pingora h2 hyper reqwest}" \
  TAG="${TAG_PREFIX}-h2-wan20m" bash "$C/libs.sh"

echo "=== 2. WAN (20ms RTT, ~1% RT loss) Dynamic-header 8 KiB API (HTTP/1.1 64par) ==="
run_in_ns env CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 BUILD=0 ROUNDS="$ROUNDS" PROFILE=bare PROTO=h1 \
  CELLS="wan20m:1:64:4000" LIBS="${LIBS_H1:-leyline fasthttp pingora hyper reqwest}" \
  TAG="${TAG_PREFIX}-h1-wan20m" bash "$C/libs.sh"

echo "=== 3. WAN (20ms RTT, ~1% RT loss) Open-loop paced Dynamic-header 8 KiB API (HTTP/2 2k/s) ==="
run_in_ns env CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 BUILD=0 MODE=paced PACED_SECONDS=5 ROUNDS="$ROUNDS" PROFILE=bare PROTO=h2 \
  CELLS="cwan20m:8:256:2000" LIBS="${LIBS_PACED_H2:-leyline h2 hyper reqwest}" \
  TAG="${TAG_PREFIX}-paced-h2-wan20m" bash "$C/libs.sh"
