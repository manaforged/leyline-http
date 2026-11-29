#!/usr/bin/env bash
set -euo pipefail

# True API / Edge Gateway benchmark suite (zero benchmark shortcuts):
# - Unique URL path per request (/api/v1/items/<seq>)
# - Unique per-request header (x-request-id: req-<seq>)
# - Reads & validates 2 dynamic response headers (x-request-id, etag) on every response
# - Dynamic per-response headers + 8 KiB payloads, matched 30s timeout, matched H2 2MiB/5MiB windows

C=$(cd "$(dirname "$0")" && pwd)
cd "$C"

TAG_PREFIX=${TAG_PREFIX:-$(date -u +%F)-gateway}
ROUNDS=${ROUNDS:-3}
BUILD=${BUILD:-1}

if [ -z "${CMP_CA:-}" ] && [ -f "$C/pki/ca.der" ]; then
  export CMP_CA=$C/pki/ca.der CMP_CERT=$C/pki/server.der CMP_KEY=$C/pki/server-key.der
fi

echo "=== 1. True Gateway 8 KiB API (HTTP/2 8x256, unique path + x-request-id + header read) ==="
CMP_GATEWAY=1 CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 TIMEOUT=30s BUILD="$BUILD" ROUNDS="$ROUNDS" PROFILE=bare PROTO=h2 \
  CELLS="gw8k:8:256:40000" LIBS="${LIBS_H2:-leyline pingora h2 hyper reqwest}" \
  TAG="${TAG_PREFIX}-h2-gw8k" bash "$C/libs.sh"

echo "=== 2. True Gateway 8 KiB API (HTTP/1.1 64par, unique path + x-request-id + header read) ==="
CMP_GATEWAY=1 CMP_DYNAMIC_HEADERS=1 CMP_BODY=8192 TIMEOUT=30s BUILD=0 ROUNDS="$ROUNDS" PROFILE=bare PROTO=h1 \
  CELLS="gw8k:1:64:20000" LIBS="${LIBS_H1:-leyline pingora hyper reqwest}" \
  TAG="${TAG_PREFIX}-h1-gw8k" bash "$C/libs.sh"
