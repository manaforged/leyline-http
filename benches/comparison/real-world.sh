#!/usr/bin/env bash
set -euo pipefail

# Real-world production API benchmark suite:
# - Dynamic per-response headers (date, x-request-id, etag, cache-control, x-cache, vary)
# - Realistic 8 KiB and 32 KiB payloads
# - Default Session API only (single apples-to-apples row per client)

C=$(cd "$(dirname "$0")" && pwd)
cd "$C"

TAG_PREFIX=${TAG_PREFIX:-$(date -u +%F)-realworld}
ROUNDS=${ROUNDS:-3}
BUILD=${BUILD:-1}

if [ -z "${CMP_CA:-}" ] && [ -f "$C/pki/ca.der" ]; then
  export CMP_CA=$C/pki/ca.der CMP_CERT=$C/pki/server.der CMP_KEY=$C/pki/server-key.der
fi

echo "=== 1. Dynamic-header 8 KiB API (HTTP/2 8x256) ==="
CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 BUILD="$BUILD" ROUNDS="$ROUNDS" PROFILE=bare PROTO=h2 \
  CELLS="dyn8k:8:256:40000" LIBS="${LIBS_H2:-leyline pingora h2 hyper reqwest}" \
  TAG="${TAG_PREFIX}-h2-dyn8k" bash "$C/libs.sh"

echo "=== 2. Dynamic-header 8 KiB API (HTTP/1.1 64par, shared Session) ==="
CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 BUILD="$BUILD" ROUNDS="$ROUNDS" PROFILE=bare PROTO=h1 \
  CELLS="dyn8k:1:64:20000" LIBS="${LIBS_H1:-leyline fasthttp pingora hyper reqwest}" \
  TAG="${TAG_PREFIX}-h1-dyn8k" bash "$C/libs.sh"

echo "=== 3. Dynamic-header 32 KiB payload (HTTP/2 8x256) ==="
CMP_DYNAMIC_HEADERS=1 CMP_BODY=32768 BUILD=0 ROUNDS="$ROUNDS" PROFILE=bare PROTO=h2 \
  CELLS="dyn32k:8:256:20000" LIBS="${LIBS_H2:-leyline pingora h2 hyper reqwest}" \
  TAG="${TAG_PREFIX}-h2-dyn32k" bash "$C/libs.sh"

echo "=== 4. Open-loop paced Dynamic-header 8 KiB API (HTTP/2 10k req/s) ==="
CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 BUILD=0 MODE=paced PACED_SECONDS=5 ROUNDS="$ROUNDS" PROFILE=bare PROTO=h2 \
  CELLS="cdyn8k:8:256:10000" LIBS="${LIBS_PACED_H2:-leyline h2 hyper reqwest}" \
  TAG="${TAG_PREFIX}-paced-h2-dyn8k" bash "$C/libs.sh"
