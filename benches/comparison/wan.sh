#!/usr/bin/env bash
set -euo pipefail

# Real-world WAN impairment benchmark suite (Linux only):
# - The origin runs in its own network namespace joined to the host by a veth pair.
# - `tc netem` on both veth ends adds WAN_DELAY with WAN_JITTER and WAN_LOSS in each direction.
# - Dynamic per-response headers + 8 KiB payloads, apples-to-apples default Session API.

C=$(cd "$(dirname "$0")" && pwd)
cd "$C"
source "$C/config.sh"

if [ "$(uname -s)" != "Linux" ]; then
  echo "wan.sh requires Linux with ip netns and tc netem" >&2
  exit 1
fi

TAG_PREFIX=${TAG_PREFIX:-$(date -u +%F)-wan}
ROUNDS=${ROUNDS:-3}
BUILD=${BUILD:-1}

if [ "$BUILD" = "1" ]; then
  BUILD=only PROTO=h2 LIBS="leyline pingora h2 hyper reqwest fasthttp" bash "$C/libs.sh"
fi

NS="leyline-wan-$$"
HOST_IF="lwh$$"
NS_IF="lwn$$"
cleanup() {
  sudo -n ip netns del "$NS" 2>/dev/null || true
  sudo -n ip link del "$HOST_IF" 2>/dev/null || true
}
trap cleanup EXIT

NETEM=(root netem limit "$WAN_NETEM_LIMIT" delay "$WAN_DELAY" loss "$WAN_LOSS")

sudo -n ip netns add "$NS"
sudo -n ip link add "$HOST_IF" type veth peer name "$NS_IF" netns "$NS"
sudo -n ip addr add "$WAN_HOST_IP/$WAN_PREFIX" dev "$HOST_IF"
sudo -n ip link set "$HOST_IF" up
sudo -n ip netns exec "$NS" ip link set lo up
sudo -n ip netns exec "$NS" ip addr add "$WAN_SERVER_IP/$WAN_PREFIX" dev "$NS_IF"
sudo -n ip netns exec "$NS" ip link set "$NS_IF" up
sudo -n tc qdisc add dev "$HOST_IF" "${NETEM[@]}"
sudo -n ip netns exec "$NS" tc qdisc add dev "$NS_IF" "${NETEM[@]}"
echo "=== netem: client side $HOST_IF, server side $NS_IF in $NS ==="
tc qdisc show dev "$HOST_IF"
sudo -n ip netns exec "$NS" tc qdisc show dev "$NS_IF"

export SERVER_NETNS=$NS SERVER_ADDR=$WAN_SERVER_IP:0 TARGET_MS=$WAN_TARGET_MS

echo "=== 1. WAN Dynamic-header 8 KiB API (HTTP/2 8x256) ==="
CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 TIMEOUT=30s BUILD=0 ROUNDS="$ROUNDS" PROFILE=bare PROTO=h2 \
  CELLS="wan20m:8:256:800000" LIBS="${LIBS_H2:-leyline pingora h2 hyper reqwest}" \
  TAG="${TAG_PREFIX}-h2-wan20m" bash "$C/libs.sh"

echo "=== 2. WAN Dynamic-header 8 KiB API (HTTP/1.1 64par) ==="
CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 TIMEOUT=30s BUILD=0 ROUNDS="$ROUNDS" PROFILE=bare PROTO=h1 \
  CELLS="wan20m:1:64:200000" LIBS="${LIBS_H1:-leyline fasthttp pingora hyper reqwest}" \
  TAG="${TAG_PREFIX}-h1-wan20m" bash "$C/libs.sh"

echo "=== 3. WAN Open-loop paced Dynamic-header 8 KiB API (HTTP/2 2k/s) ==="
CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 TIMEOUT=30s BUILD=0 MODE=paced PACED_SECONDS="${PACED_SECONDS:-10}" ROUNDS="$ROUNDS" PROFILE=bare PROTO=h2 \
  CELLS="cwan20m:8:256:2000" LIBS="${LIBS_PACED_H2:-leyline h2 hyper reqwest}" \
  TAG="${TAG_PREFIX}-paced-h2-wan20m" bash "$C/libs.sh"
