#!/usr/bin/env bash
set -uo pipefail
C=$(cd "$(dirname "$0")" && pwd); cd "$C"; ROOT=$(cd ../.. && pwd)
source "$C/config.sh"; source "$C/pki.sh"
die() { echo "$*" >&2; exit 1; }
PROTO=${PROTO:-h2}; export CMP_PROTO=$PROTO; export CMP_TLS=${CMP_TLS:-matched}
PROFILE=${PROFILE:-bare}; TIMEOUT=${TIMEOUT:-default}; export CMP_TIMEOUT=$TIMEOUT; LOAD_BEFORE=$(cut -d' ' -f1-3 /proc/loadavg)
[[ $PROFILE =~ ^(bare|chrome[0-9]*)$ ]] || { echo "PROFILE must be bare, chrome or chrome<N>, got $PROFILE" >&2; exit 1; }
[[ $TIMEOUT =~ ^(default|none|[1-9][0-9]*s)$ ]] || { echo "TIMEOUT must be default, none or <N>s, got $TIMEOUT" >&2; exit 1; }
if [ "$PROFILE" = bare ]; then
  export CMP_HEADERS=${CMP_HEADERS:-$C/request-headers.tsv}
else
  unset CMP_HEADERS
  LIBS=${LIBS:-leyline wreq tlsclient}; kept=""
  for lib in $LIBS; do case $lib in leyline|leyline-nt|leyline-cores|leyline-tuned|leyline-blocking|leyline-python|leyline-python-sync|leyline-node|wreq|tlsclient) kept="$kept $lib" ;; *) echo "$lib has no browser profile; left out" >&2 ;; esac; done
  LIBS=${kept# }
  [[ " $LIBS " == *" leyline "* ]] || { echo "PROFILE=$PROFILE needs leyline in LIBS: its headers are the reference" >&2; exit 1; }
fi
mkdir -p bin; R=${ROUNDS:-10}
source_hash() {
  bash "$C/source-hash.sh" "$ROOT"
}
DOTNET=${DOTNET:-dotnet}
PYTHON=${PYTHON:-python3}
if [ "$PROTO" = h1 ]; then
  LIBS=${LIBS:-floor leyline leyline-cores leyline-blocking fasthttp ureq hyper}
  CELLS=${CELLS:-seq:1:1:20000 8par:1:8:100000 64par:1:64:200000}
else
  LIBS=${LIBS:-leyline leyline-cores h2 hyper}
  CELLS=${CELLS:-seq:1:1:20000 1c64:1:64:200000 8c8:8:8:200000 8c256:8:256:400000}
fi
if [ "$TIMEOUT" != default ]; then
  for lib in $LIBS; do
    case $lib in
      leyline|leyline-nt|leyline-cores|leyline-tuned|leyline-blocking|cand-*|reqwest|hyper|h2|curl|wreq|ureq|nethttp|tlsclient|fasthttp|pingora) ;;
      floor) [ "$TIMEOUT" = none ] || { echo "floor has no request timeout; it cannot honour TIMEOUT=$TIMEOUT" >&2; exit 1; } ;;
      *) echo "$lib does not read CMP_TIMEOUT; it cannot honour TIMEOUT=$TIMEOUT" >&2; exit 1 ;;
    esac
  done
fi
[ $((PACED_SECONDS * 1000)) -ge "$MIN_WINDOW_MS" ] || die "PACED_SECONDS=$PACED_SECONDS is under MIN_WINDOW_MS=$MIN_WINDOW_MS"
[ "$TARGET_MS" -ge "$MIN_WINDOW_MS" ] || die "TARGET_MS=$TARGET_MS is under MIN_WINDOW_MS=$MIN_WINDOW_MS"
pki_ensure "${SERVER_ADDR%:*}" || exit 1
if git -C "$ROOT" rev-parse HEAD >/dev/null 2>&1; then
  LEYLINE_COMMIT="$(git -C "$ROOT" rev-parse HEAD) $(git -C "$ROOT" status --porcelain --untracked-files=no | grep -q . && echo dirty || echo clean)"
else
  LEYLINE_COMMIT="unknown (not a git checkout)"
fi

cpu_groups() {
  local d
  for d in /sys/devices/system/cpu/cpu[0-9]*/cache/index[0-9]*; do
    [ "$(cat "$d/level" 2>/dev/null)" = 3 ] && cat "$d/shared_cpu_list"
  done | sort -u | sort -n
}
derive_cpus() {
  local -a groups; local half
  if [ -n "${SERVER_CPUS:-}" ] || [ -n "${CLIENT_CPUS:-}" ]; then
    [ -n "${SERVER_CPUS:-}" ] && [ -n "${CLIENT_CPUS:-}" ] || die "set both SERVER_CPUS and CLIENT_CPUS, or neither"
    CPU_SOURCE=env; return
  fi
  [ "$PIN" = 1 ] || { CPU_SOURCE=unpinned; return; }
  mapfile -t groups < <(cpu_groups)
  if [ "${#groups[@]}" -ge 2 ]; then
    SERVER_CPUS=${groups[0]} CLIENT_CPUS=${groups[1]} CPU_SOURCE=l3-domains
    return
  fi
  mapfile -t groups < <(sort -u /sys/devices/system/cpu/cpu[0-9]*/topology/thread_siblings_list | sort -n)
  half=$(( ${#groups[@]} / 2 ))
  [ "$half" -ge 1 ] || die "cannot split the CPUs into server and client sets; set SERVER_CPUS and CLIENT_CPUS, or PIN=0"
  SERVER_CPUS=$(IFS=,; echo "${groups[*]:0:half}") CLIENT_CPUS=$(IFS=,; echo "${groups[*]:half}") CPU_SOURCE=core-split
}
derive_cpus
SPIN=(); [ -n "${SERVER_CPUS:-}" ] && SPIN=(taskset -c "$SERVER_CPUS")
if [ -n "${SERVER_NETNS:-}" ]; then
  CLIENT_IF=$(ip -o route get "${SERVER_ADDR%:*}" | awk '{ for (i = 1; i < NF; i++) if ($i == "dev") print $(i + 1) }')
  tc qdisc show dev "$CLIENT_IF" | grep -q netem || die "SERVER_NETNS=$SERVER_NETNS but $CLIENT_IF, the route to ${SERVER_ADDR%:*}, has no netem qdisc"
  sudo -n ip netns exec "$SERVER_NETNS" tc qdisc show | grep -q netem || die "SERVER_NETNS=$SERVER_NETNS has no netem qdisc"
  SENV=(); for v in $(compgen -e | grep '^CMP_'); do SENV+=("$v=${!v}"); done
  SPIN=(sudo -n ip netns exec "$SERVER_NETNS" sudo -n -u "$(id -un)" env "${SENV[@]}" "${SPIN[@]}")
fi
CPIN=(); [ -n "${CLIENT_CPUS:-}" ] && CPIN=(taskset -c "$CLIENT_CPUS")

if [ "${BUILD:-1}" = 1 ] || [ "${BUILD:-1}" = only ]; then
  (cd .. && cargo build --release -q --example origin && cp target/release/examples/origin comparison/bin/server) || exit 1
  for lib in $LIBS; do
    case $lib in
      leyline|leyline-nt|leyline-cores|leyline-tuned|leyline-blocking)
        (cd leyline-client && cargo build --release -q && cp target/release/leyline-cmp-client ../bin/leyline && cp target/release/leyline-blocking ../bin/leyline-blocking) && source_hash > bin/leyline.source_hash ;;
      reqwest|hyper|h2|curl|wreq|ureq|pingora)
        (cd "$lib-client" && cargo build --release -q && b=$lib-cmp-client && { [ -f "target/release/$b" ] || b=$lib; } && cp "target/release/$b" "../bin/$lib") ;;
      floor) (cd floor-client && cargo build --release -q && cp target/release/floor ../bin/floor) ;;
      nethttp|tlsclient|fasthttp) (cd go && go build -o "../bin/$lib" "./$lib") ;;
      dotnet-httpclient) (cd dotnet-client && $DOTNET publish -c Release -o bin --nologo -v q) ;;
      undici|axios|fetch|got) (cd node-client && npm ci --silent) ;;
      okhttp|apache-httpclient) sh java-client/fetch-deps.sh >/dev/null ;;
    esac || exit 1
  done
  [ "${BUILD:-1}" = only ] && exit 0
fi

LCH=bare
if [ "$PROFILE" != bare ]; then
  versions() { case $1 in leyline|leyline-nt|leyline-cores|leyline-tuned|leyline-blocking) ls "$ROOT/crates/leyline/profiles/chrome" | sed -n 's/^\([0-9]*\)\.toml$/\1/p' ;; leyline-python) "$PYTHON" "$C/python-client/leyline_client.py" profiles ;; leyline-node) node "$C/node-client/leyline.mjs" profiles ;; *) "$C/bin/$1" profiles ;; esac; }
  if [ "$PROFILE" = chrome ]; then
    N=$(for lib in $LIBS; do versions "$lib" | sort -u; done | sort -n | uniq -c | awk -v n="$(wc -w <<<"$LIBS")" '$1 == n {v = $2} END {print v}')
    [ -n "$N" ] || { echo "no Chrome version is common to: $LIBS" >&2; exit 1; }
    PROFILE=chrome$N
  fi
  export CMP_CHROME=${PROFILE#chrome}; LCH=$CMP_CHROME
  for lib in $LIBS; do
    versions "$lib" | grep -qx "$CMP_CHROME" || { echo "$lib has no Chrome $CMP_CHROME profile; it has: $(versions "$lib" | sort -n | paste -sd' ')" >&2; exit 1; }
  done
fi
OUT=$C/results/${TAG:-$(date -u +%F)-libs-$PROTO-$PROFILE-timeout-$TIMEOUT}
[ -z "$(ls -A "$OUT" 2>/dev/null)" ] || die "$OUT already holds results; pick a new TAG"
mkdir -p "$OUT"

CP=$(ls "$C"/java-client/lib/*.jar 2>/dev/null | paste -sd:)
declare -A CMD=(
  [leyline]="env LEYLINE_CHROME=$LCH $C/bin/leyline" [leyline-nt]="env CMP_TIMEOUT=none LEYLINE_CHROME=$LCH $C/bin/leyline" [leyline-cores]="env CMP_CORES=auto LEYLINE_CHROME=$LCH $C/bin/leyline" [leyline-tuned]="env CMP_EVENT_INTERVAL=4 LEYLINE_CHROME=$LCH $C/bin/leyline" [leyline-blocking]="env LEYLINE_CHROME=$LCH $C/bin/leyline-blocking" [floor]="$C/bin/floor"
  [reqwest]="$C/bin/reqwest" [hyper]="$C/bin/hyper" [pingora]="$C/bin/pingora"
  [h2]="$C/bin/h2" [curl]="$C/bin/curl" [wreq]="$C/bin/wreq" [nethttp]="$C/bin/nethttp" [tlsclient]="$C/bin/tlsclient"
  [undici]="node $C/node-client/undici.mjs" [node-http2]="node $C/node-client/http2.mjs" [fetch]="node $C/node-client/fetch.mjs" [got]="node $C/node-client/got.mjs"
  [httpx]="$PYTHON -Es $C/python-client/httpx_client.py" [curl-cffi]="$PYTHON -Es $C/python-client/curl_cffi_client.py" [rnet]="$PYTHON -Es $C/python-client/rnet_client.py" [niquests]="$PYTHON -Es $C/python-client/niquests_client.py" [pycurl]="$PYTHON -Es $C/python-client/pycurl_client.py"
  [leyline-python]="$PYTHON -Es $C/python-client/leyline_client.py" [leyline-python-sync]="$PYTHON -Es $C/python-client/leyline_sync_client.py" [leyline-node]="node $C/node-client/leyline.mjs"
  [jdk-httpclient]="java $C/java-client/JdkClient.java" [okhttp]="java -cp $CP $C/java-client/OkClient.java"
  [apache-httpclient]="java -cp $CP $C/java-client/ApacheClient.java" [dotnet-httpclient]="$DOTNET $C/dotnet-client/bin/dotnet-client.dll"
  [ureq]="$C/bin/ureq" [fasthttp]="$C/bin/fasthttp" [axios]="node $C/node-client/axios.mjs"
  [requests]="$PYTHON -Es $C/python-client/requests_client.py" [aiohttp]="$PYTHON -Es $C/python-client/aiohttp_client.py"
)
declare -A DIV=([httpx]=20 [requests]=20 [aiohttp]=10 [curl-cffi]=10 [rnet]=4 [niquests]=20 [pycurl]=4 [undici]=4 [node-http2]=4 [axios]=4 [fetch]=4 [got]=10 [jdk-httpclient]=2 [okhttp]=2 [apache-httpclient]=2)
for lib in $LIBS; do case $lib in cand-*) CMD[$lib]="env LEYLINE_CHROME=$LCH $C/bin/$lib" ;; esac; done

ORIGINS=()
trap 'kill "${ORIGINS[@]}" 2>/dev/null' EXIT
origin() {
  local log=$1; shift
  "$@" > "$log" 2>&1 & ORIGIN_PID=$!; ORIGINS+=("$ORIGIN_PID"); ORIGIN_URL=""
  for _ in $(seq 1 100); do
    ORIGIN_URL=$(grep -oE "https://[0-9.]+:[0-9]+/" "$log" | head -1); [ -n "$ORIGIN_URL" ] && return 0; sleep 0.1
  done
  die "origin never listened; see $log"
}
stop_origin() { kill "$1" 2>/dev/null; wait "$1" 2>/dev/null; }
origin "$OUT/server.log" "${SPIN[@]}" bin/server "$SERVER_ADDR"; U=$ORIGIN_URL

reject_check() {
  local kind=$1 lib out code; shift
  origin "$OUT/tls-$kind.log" "$@" bin/server 127.0.0.1:0
  for lib in $LIBS; do
    [ "$lib" = floor ] && { echo "floor $kind not-checked: the reference floor does not verify certificates" >> "$OUT/tls.txt"; continue; }
    out=$(timeout "$EQUIV_TIMEOUT" ${CMD[$lib]} "$ORIGIN_URL" equiv 2>&1); code=$?
    grep -q "status=200" <<<"$out" && { stop_origin "$ORIGIN_PID"; die "$lib accepted a $kind certificate; refusing to measure"; }
    echo "$lib $kind rejected exit=$code" >> "$OUT/tls.txt"
  done
  stop_origin "$ORIGIN_PID"
}
: > "$OUT/tls.txt"
reject_check untrusted-issuer env -u CMP_CERT -u CMP_KEY
CERT_VERIFICATION=enabled-issuer-only
if [ -n "${CMP_WRONG_CERT:-}" ]; then
  reject_check wrong-hostname env CMP_CERT="$CMP_WRONG_CERT" CMP_KEY="$CMP_WRONG_KEY"
  CERT_VERIFICATION=enabled
fi
[[ " $LIBS " == *" floor "* ]] && CERT_VERIFICATION="$CERT_VERIFICATION floor-unverified"

for lib in $LIBS; do
  if [ -n "${CMP_BODY:-}" ]; then
    ${CMD[$lib]} "$U" equiv 2>&1 | grep -q "status=200 .*len=$CMP_BODY" || { echo "$lib failed the body check" >&2; exit 1; }
  else
    ${CMD[$lib]} "$U" equiv 2>&1 | grep -q "status=200 fnv=5df04559e15e1bf4 len=10" || { echo "$lib failed the body check" >&2; exit 1; }
  fi
done

WANT=$(awk -F'\t' '{print tolower($1) ": " $2}' "${CMP_HEADERS:-/dev/null}" | LC_ALL=C sort | paste -sd'\n' -)
HOP='^(host|connection|keep-alive|te|upgrade|http2-settings|proxy-connection|transfer-encoding):'
NAMES='header names (hyper map order; pseudo-headers not shown)'
origin "$OUT/audit.log" env CMP_LOG_HEADERS=1 CMP_LOG_PROTO=1 bin/server 127.0.0.1:0; AUDIT=$ORIGIN_PID A=$ORIGIN_URL
: > "$OUT/headers.txt"; REF=""
audit=$LIBS; [ "$PROFILE" = bare ] || audit="leyline $(tr ' ' '\n' <<<"$LIBS" | grep -vx leyline | paste -sd' ' -)"
for lib in $audit; do
  seen=$(wc -l < "$OUT/audit.log")
  ${CMD[$lib]} "$A" equiv >/dev/null 2>&1
  new=$(tail -n +"$((seen + 1))" "$OUT/audit.log")
  got=$(grep '^HEADERS ' <<<"$new" | awk '!s[$0]++')
  [ "$(grep -c . <<<"$got")" = 1 ] || { printf '%s sent %s distinct header sets\n' "$lib" "$(grep -c . <<<"$got")" >&2; kill $AUDIT; exit 1; }
  fields=$(sed 's/^HEADERS //' <<<"$got" | tr '\037' '\n')
  { echo "$lib $NAMES: $(cut -d: -f1 <<<"$fields" | paste -sd' ' -)"; sed 's/^/  /' <<<"$fields"; echo "$lib $(grep -m1 '^TLS ' <<<"$new")"; } >> "$OUT/headers.txt"
  e2e=$(grep -vE "$HOP" <<<"$fields")
  if [ "$PROFILE" = bare ]; then
    [ "$(LC_ALL=C sort <<<"$e2e")" = "$WANT" ] || { printf '%s sent different headers:\n%s\nwant:\n%s\n' "$lib" "$e2e" "$WANT" >&2; kill $AUDIT; exit 1; }
    continue
  fi
  names=$(cut -d: -f1 <<<"$e2e" | LC_ALL=C sort -u)
  if [ "$lib" = leyline ]; then
    REF=$names; sed 's/: /\t/' <<<"$e2e" > "$OUT/profile-headers.tsv"
    CMD[tlsclient]="env CMP_HEADERS=$OUT/profile-headers.tsv $C/bin/tlsclient"
  elif [ "$names" != "$REF" ]; then
    printf '%s header names differ from leyline %s (< leyline, > %s):\n%s\n' "$lib" "$PROFILE" "$lib" "$(diff <(echo "$REF") <(echo "$names") | grep '^[<>]')" >&2; kill $AUDIT; exit 1
  fi
done
stop_origin "$AUDIT"
if [ "$PROFILE" = bare ]; then
  echo "all clients sent: $(paste -sd';' <<<"$WANT" | sed 's/;/; /g')" >> "$OUT/headers.txt"
else
  echo "name gate passed: $audit sent the same $(grep -c . <<<"$REF") header names as leyline $PROFILE: $(paste -sd' ' <<<"$REF")" >> "$OUT/headers.txt"
fi
cat "$OUT/headers.txt"

P=${U##*:}; P=${P%/}
: > "$OUT/conns.txt"
if [ "${SKIP_CONNS:-0}" != 1 ]; then
  for cell in $CELLS; do IFS=: read -r name conns streams n <<<"$cell"; [ "$name" = seq ] && continue
    for lib in $LIBS; do
      CMP_CONNECTIONS=$conns "${CPIN[@]}" ${CMD[$lib]} "$U" 1 0 100000000 "$streams" </dev/null >/dev/null 2>&1 & X=$!
      want=$conns; [ "$PROTO" = h1 ] && want=$streams
      for _ in $(seq 30); do seen=$(ss -Htn state established "( dport = :$P )" | wc -l); [ "$seen" -ge "$want" ] && break; sleep 0.1; done
      echo "$name $lib $seen" >> "$OUT/conns.txt"
      pkill -P $X; kill $X; wait $X 2>/dev/null
    done
  done
fi

run_wall() {
  local w0 w1 args=("$U" 1 0 "$4" "$3")
  [ "$3" = 0 ] && args=("$U" "$4" 0 1 1)
  w0=$(date +%s%N)
  CMP_CONNECTIONS=$2 timeout "$RUN_TIMEOUT" "${CPIN[@]}" ${CMD[$1]} "${args[@]}" </dev/null >/dev/null 2>>"$OUT/stderr.$1" || return
  w1=$(date +%s%N)
  echo $((w1 - w0))
}

run() {
  local st=$OUT/stat.$$ w0 w1 args=("$U" 1 0 "$4" "$3")
  [ "$3" = 0 ] && args=("$U" "$4" 0 1 1)
  w0=$(date +%s%N)
  CMP_CONNECTIONS=$2 timeout "$RUN_TIMEOUT" perf stat -x, -e instructions:u,task-clock -o "$st" "${CPIN[@]}" /usr/bin/time -f %M -o "$st.rss" ${CMD[$1]} "${args[@]}" </dev/null >/dev/null 2>>"$OUT/stderr.$1" || return
  w1=$(date +%s%N)
  echo "$(grep instructions "$st" | cut -d, -f1) $(grep task-clock "$st" | cut -d, -f1) $((w1 - w0)) $(tail -1 "$st.rss")"
}

: > "$OUT/rows.txt"
: > "$OUT/rss.txt"
: > "$OUT/order.txt"
: > "$OUT/gate.txt"
: > "$OUT/resize.log"
declare -A SIZED
if [ -n "${SIZED_CACHE:-}" ] && [ -f "$SIZED_CACHE" ]; then
  while read -r key val; do [ -n "$key" ] && SIZED[$key]=$val; done < "$SIZED_CACHE"
fi
PINNED_CPU_RE=""
if [ -n "${SERVER_CPUS:-}${CLIENT_CPUS:-}" ]; then
  PINNED_CPU_RE=$(python3 -c '
import sys
cpus = set()
for spec in sys.argv[1:]:
    for part in spec.split(","):
        part = part.strip()
        if not part: continue
        if "-" in part:
            a, b = part.split("-", 1)
            cpus.update(range(int(a), int(b) + 1))
        else:
            cpus.add(int(part))
if cpus:
    print("^cpu(" + "|".join(str(c) for c in sorted(cpus)) + ") ")
' "${SERVER_CPUS:-}" "${CLIENT_CPUS:-}")
fi
stat_sample() {
  if [ -n "$PINNED_CPU_RE" ]; then
    awk -v re="$PINNED_CPU_RE" '$0 ~ re { t += $2+$3+$4+$5+$6+$7+$8+$9; i += $5+$6 } END { print t, i }' /proc/stat
  else
    awk '$1 == "cpu" { print $2+$3+$4+$5+$6+$7+$8+$9, $5+$6; exit }' /proc/stat
  fi
}
busy_percent() {
  local t1 i1 t2 i2 dt
  read -r t1 i1 < <(stat_sample); sleep "$IDLE_GATE_SAMPLE"
  read -r t2 i2 < <(stat_sample); dt=$((t2 - t1))
  [ "$dt" -gt 0 ] && echo $(( 100 * (dt - (i2 - i1)) / dt )) || echo 0
}
idle_gate() {
  local busy start=$SECONDS
  busy=$(busy_percent)
  if [ "$IDLE_GATE" != off ]; then
    until [ "$busy" -lt "$IDLE_GATE" ]; do
      [ $((SECONDS - start)) -lt "$IDLE_GATE_MAX" ] || die "idle gate: measured CPUs still ${busy}% busy after ${IDLE_GATE_MAX}s before $lib $name round $r"
      busy=$(busy_percent)
    done
  fi
  echo "$r $name $lib busy_pct=$busy waited_s=$((SECONDS - start)) loadavg=$(cut -d' ' -f1 /proc/loadavg)" >> "$OUT/gate.txt"
}
rotate() {
  local -a l=($LIBS); local k=$(( $1 % ${#l[@]} ))
  echo "${l[*]:k} ${l[*]:0:k}"
}
count() {
  local m=${SIZED[$1]}
  [ "$2" -gt 0 ] && m=$((m / $2 * $2))
  [ "$m" -gt 0 ] || m=$(( $2 > 0 ? $2 : 1 ))
  echo "$m"
}
calibrate() {
  local lib=$1 name=$2 conns=$3 streams=$4 limit=$5 m a b dt=0 mult next half
  half=$((limit / 2))
  [ -n "${SIZED[$name.$lib]:-}" ] && return
  m=$(( streams > 0 ? streams * 32 : 1024 ))
  [ "$half" -lt 1 ] && half=1
  [ "$m" -gt "$half" ] && m=$half
  a=$(run_wall "$lib" "$conns" "$streams" "$m")
  while :; do
    [ $((2 * m)) -le "$limit" ] || break
    b=$(run_wall "$lib" "$conns" "$streams" $((2 * m)))
    dt=$(( b - a ))
    [ "$dt" -ge 50000000 ] && break
    if [ "$dt" -gt 1000000 ]; then
      mult=$(( 50000000 / dt + 1 ))
      [ "$mult" -lt 2 ] && mult=2
      [ "$mult" -gt 8 ] && mult=8
      next=$(( m * mult ))
      [ "$next" -gt "$half" ] && next=$half
      if [ "$next" -le "$m" ]; then
        break
      elif [ "$next" -eq $((2 * m)) ]; then
        m=$next; a=$b
      else
        m=$next; a=$(run_wall "$lib" "$conns" "$streams" "$m")
      fi
    else
      next=$((2 * m))
      [ "$next" -gt "$half" ] && break
      m=$next; a=$b
    fi
  done
  m=$(( m * TARGET_MS * 1000000 / (dt > 0 ? dt : 1) ))
  SIZED[$name.$lib]=$(( m > 0 ? m : 1 ))
  [ -n "${SIZED_CACHE:-}" ] && echo "$name.$lib ${SIZED[$name.$lib]}" >> "$SIZED_CACHE"
}
measure_row() {
  local lib=$1 conns=$2 streams=$3 m try win ra rb a b
  for try in $(seq 0 "$WINDOW_RETRIES"); do
    m=$(count "$name.$lib" "$streams")
    idle_gate
    ra=$(run "$lib" "$conns" "$streams" "$m") || return 1
    rb=$(run "$lib" "$conns" "$streams" $((2 * m))) || return 1
    read -r -a a <<<"$ra"; read -r -a b <<<"$rb"
    [ "${#a[@]}" = 4 ] && [ "${#b[@]}" = 4 ] || return 1
    win=$(( b[2] - a[2] ))
    SIZED[$name.$lib]=$(( m * TARGET_MS * 1000000 / (win > 0 ? win : 1) ))
    if [ "$win" -ge $((MIN_WINDOW_MS * 1000000)) ]; then
      echo "$r $name $lib ${a[3]}" >> "$OUT/rss.txt"; echo "$r $name $lib ${b[3]}" >> "$OUT/rss.txt"
      ROW="$m ${a[0]} ${a[1]} ${a[2]} $((2 * m)) ${b[0]} ${b[1]} ${b[2]} $(awk -v w="$win" 'BEGIN { printf "%.3f", w / 1e9 }')"
      return 0
    fi
    echo "$r $name $lib window_ms=$((win / 1000000)) under $MIN_WINDOW_MS; next count ${SIZED[$name.$lib]}" >> "$OUT/resize.log"
  done
  echo "$lib never reached a ${MIN_WINDOW_MS} ms window in $name round $r; see $OUT/resize.log" >&2
  return 1
}
paced() {
  local st=$OUT/stat.$$ line
  line=$(CMP_CONNECTIONS=$2 timeout "$RUN_TIMEOUT" perf stat -x, -e task-clock -o "$st" "${CPIN[@]}" /usr/bin/time -f %M -o "$st.rss" ${CMD[$1]} "$U" paced "$4" "$PACED_SECONDS" "$3" </dev/null 2>>"$OUT/stderr.$1" | grep '^PACED ') || return
  field() { sed -n "s/.* $1=\([0-9.]*\).*/\1/p" <<<"$line"; }
  echo "$4 $PACED_SECONDS $(field completed) $(field rps) $(field corrected_p50_us) $(field corrected_p99_us) $(field corrected_p999_us) $(field service_p50_us) $(field service_p99_us) $(field service_p999_us) $(tail -1 "$st.rss") $(grep task-clock "$st" | cut -d, -f1)"
}
if [ "${MODE:-throughput}" = paced ]; then
  for w in $(seq 1 "$WARMUP_ROUNDS"); do r=warmup$w
    for cell in $CELLS; do IFS=: read -r name conns workers rate <<<"$cell"
      echo "$r $name $LIBS" >> "$OUT/order.txt"
      for lib in $LIBS; do
        idle_gate
        [ "$(paced "$lib" "$conns" "$workers" "$rate" | wc -w)" = 12 ] || die "$lib failed in paced warm-up of $name; see $OUT/stderr.$lib"
      done
    done
  done
  for r in $(seq 1 "$R"); do
    for cell in $CELLS; do IFS=: read -r name conns workers rate <<<"$cell"
      order=$(rotate "$r"); echo "$r $name $order" >> "$OUT/order.txt"
      for lib in $order; do
        idle_gate
        row="$r $name $lib $(paced "$lib" "$conns" "$workers" "$rate")"
        [ "$(wc -w <<<"$row")" = 15 ] || die "$lib failed in paced round $r of $name; see $OUT/stderr.$lib"
        read -r -a f <<<"$row"; echo "$r $name $lib ${f[13]}" >> "$OUT/rss.txt"
        echo "$row" | tee -a "$OUT/rows.txt"
      done
    done
  done
else
declare -A DECIDED
for cell in $CELLS; do IFS=: read -r name conns streams n <<<"$cell"; [ "$name" = seq ] && streams=0
  for lib in $LIBS; do calibrate "$lib" "$name" "$conns" "$streams" $((n / ${DIV[$lib]:-1})); done
done
for w in $(seq 1 "$WARMUP_ROUNDS"); do r=warmup$w
  for cell in $CELLS; do IFS=: read -r name conns streams n <<<"$cell"; [ "$name" = seq ] && streams=0
    echo "$r $name $LIBS" >> "$OUT/order.txt"
    for lib in $LIBS; do
      idle_gate
      [ -n "$(run_wall "$lib" "$conns" "$streams" "$(count "$name.$lib" "$streams")")" ] || die "$lib failed in warm-up of $name; see $OUT/stderr.$lib"
    done
  done
done
for r in $(seq 1 "$R"); do
  for cell in $CELLS; do IFS=: read -r name conns streams n <<<"$cell"; [ "$name" = seq ] && streams=0
    order=$(rotate "$r"); echo "$r $name $order" >> "$OUT/order.txt"
    for lib in $order; do
      [ -z "${DECIDED[$name.$lib]:-}" ] || continue
      measure_row "$lib" "$conns" "$streams" || die "$lib failed in round $r of $name; see $OUT/stderr.$lib"
      echo "$r $name $lib $ROW" | tee -a "$OUT/rows.txt"
    done
  done
  if [ -n "${STOP_REF:-}" ]; then
    while read -r name lib; do [ -n "$name" ] && DECIDED[$name.$lib]=1; done < <(python3 "$C/libs-stop.py" "$OUT/rows.txt" "$STOP_REF")
  fi
done
fi

tls_backends() {
  local lock
  for lock in */Cargo.lock; do
    awk -v c="${lock%%-client/Cargo.lock}" '
      /^name = / { n = $3; gsub(/"/, "", n); next }
      /^version = / && n ~ /^(leyline-bssl-sys|btls-sys|rustls|pingora-rustls|aws-lc-sys|ring|openssl-sys|curl-sys)$/ {
        v = $3; gsub(/"/, "", v); s = s " " n "=" v
        if (b == "") b = n ~ /bssl|btls/ ? "BoringSSL" : n ~ /openssl|curl/ ? "OpenSSL" : n ~ /rustls/ ? "rustls" : ""
      }
      /^$/ { n = "" }
      END { print "tls_backend " c " " (b == "" ? "none" : b) s }' "$lock"
  done
  echo "tls_backend go crypto/tls (nethttp, fasthttp) utls (tlsclient) $(go version 2>/dev/null | cut -d' ' -f3)"
}
if [ -n "${SERVER_NETNS:-}" ]; then
  { echo "client side ($CLIENT_IF):"; tc -s qdisc show dev "$CLIENT_IF"; echo "server side ($SERVER_NETNS):"; sudo -n ip netns exec "$SERVER_NETNS" tc -s qdisc show; } > "$OUT/qdisc.txt"
fi
{
  echo "stop_ref ${STOP_REF:-none} stop_min_rounds ${STOP_MIN_ROUNDS:-3} stop_margin ${STOP_MARGIN:-0.05}"
  echo "date_utc $(date -u +%FT%TZ)"; echo "kernel $(uname -r)"; echo "loadavg_before $LOAD_BEFORE"; echo "loadavg_after $(cut -d' ' -f1-3 /proc/loadavg)"
  echo "governor $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null)"
  echo "cpu $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs)"
  echo "server_cpus ${SERVER_CPUS:-any} client_cpus ${CLIENT_CPUS:-any} cpu_source $CPU_SOURCE"
  echo "idle_gate busy_under_pct $IDLE_GATE sample_s $IDLE_GATE_SAMPLE max_wait_s $IDLE_GATE_MAX busy_pct_max $(grep -oE 'busy_pct=[0-9]+' "$OUT/gate.txt" | cut -d= -f2 | sort -n | tail -1)"
  echo "window min_ms $MIN_WINDOW_MS target_ms $TARGET_MS shortest_s $(awk 'NF == 12 { print $12 }' "$OUT/rows.txt" | sort -n | head -1) resized $(grep -c . "$OUT/resize.log")"
  echo "order latin-square rotation per round; warmup_rounds $WARMUP_ROUNDS discarded; see order.txt"
  if [ -n "${SERVER_NETNS:-}" ]; then
    echo "server_addr $SERVER_ADDR netns $SERVER_NETNS link veth"
    echo "qdisc_client $CLIENT_IF $(tc qdisc show dev "$CLIENT_IF" | grep netem | paste -sd';' -)"
    echo "qdisc_server $(sudo -n ip netns exec "$SERVER_NETNS" tc qdisc show | grep netem | paste -sd';' -)"
  else
    echo "server_addr $SERVER_ADDR netns none link loopback"
  fi
  if [ -f bin/leyline.source_hash ]; then
    echo "leyline_source_hash $(cat bin/leyline.source_hash)"
    [ "$(source_hash)" = "$(cat bin/leyline.source_hash)" ] || echo "leyline_source_hash_now $(source_hash) (tree changed after bin/leyline was built)"
  else
    echo "leyline_source_hash unknown (bin/leyline was not built by libs.sh)"
  fi
  echo "leyline_commit $LEYLINE_COMMIT"
  echo "profile $PROFILE"; echo "timeout $TIMEOUT"; echo "leyline_chrome $LCH"; echo "tls $CMP_TLS"
  echo "certificate_verification $CERT_VERIFICATION"
  echo "certificate_checks $(cut -d' ' -f2 "$OUT/tls.txt" | sort -u | paste -sd' ' -); see tls.txt"
  echo "pki $PKI_SOURCE"
  echo "ca_sha256 $(sha256sum "$CMP_CA" | cut -d' ' -f1)"
  echo "server_cert_sha256 $(sha256sum "$CMP_CERT" | cut -d' ' -f1)"
  tls_backends
  for lock in */Cargo.lock; do grep -A1 -E '^name = "(leyline-http|reqwest|hyper|hyper-util|h2|wreq|curl-sys|pingora-core)"$' "$lock" | paste -sd' ' | sed "s#^#$lock #"; done
  echo "go $(go version 2>/dev/null)"; echo "node $(node --version) builtin_undici $(node -p 'process.versions.undici') $(for p in undici axios got; do echo "$p $(node -p "require('$C/node-client/node_modules/$p/package.json').version" 2>/dev/null)"; done | paste -sd' ')"
  echo "python $($PYTHON -V 2>&1) $($PYTHON -m pip freeze 2>/dev/null | grep -E '^(httpx|h2|httpcore|aiohttp|requests|urllib3|curl_cffi|rnet|niquests|urllib3-future|jh2|qh3|pycurl)==' | paste -sd' ') $($PYTHON -c 'import pycurl; print(pycurl.version)' 2>/dev/null)"
  if [[ " $LIBS " == *" leyline-python "* ]]; then
    "$PYTHON" -c 'import hashlib,pathlib,sys,leyline,leyline._leyline as native,leyline._session as wrapper; print("leyline_python_version",leyline.__version__); print("leyline_python_native_sha256",hashlib.sha256(pathlib.Path(native.__file__).read_bytes()).hexdigest()); paths=[native.__file__,wrapper.__file__,*sys.argv[1:]]; print("leyline_python_artifact_sha256",hashlib.sha256(b"".join(hashlib.sha256(pathlib.Path(p).read_bytes()).digest() for p in paths)).hexdigest())' "$C/python-client/leyline_client.py" "$C/python-client/harness.py"
  fi
  if [[ " $LIBS " == *" leyline-node "* ]]; then
    (cd "$C/node-client" && node -e 'const fs=require("node:fs"),crypto=require("node:crypto"),p=require("leyline-http"),digest=name=>crypto.createHash("sha256").update(fs.readFileSync(name)).digest(); console.log("leyline_node_version",p.version()); const native=Object.keys(require.cache).filter(n=>n.endsWith(".node")); for(const name of native) console.log("leyline_node_native_sha256",digest(name).toString("hex")); console.log("leyline_node_artifact_sha256",crypto.createHash("sha256").update(Buffer.concat([...native,require.resolve("leyline-http"),...process.argv.slice(1)].map(digest))).digest("hex"))' "$C/node-client/leyline.mjs" "$C/node-client/harness.mjs")
  fi
  echo "java $(java -version 2>&1 | head -1)"; echo "okhttp $(ls java-client/lib | paste -sd' ')"
  echo "dotnet $($DOTNET --version 2>/dev/null)"; echo "proto $PROTO"; echo "mode ${MODE:-throughput} paced_seconds $PACED_SECONDS"
  (cd bin && sha256sum server floor leyline leyline-blocking reqwest hyper h2 curl wreq ureq nethttp tlsclient fasthttp pingora 2>/dev/null)
} > "$OUT/receipts.txt"
python3 "$C/libs-table.py" "$OUT/rows.txt" | tee "$OUT/table.txt"
ARTIFACTS="rows.txt receipts.txt table.txt headers.txt tls.txt order.txt gate.txt rss.txt server.log"
[ -n "${SERVER_NETNS:-}" ] && ARTIFACTS="$ARTIFACTS qdisc.txt"
for f in $ARTIFACTS; do [ -s "$OUT/$f" ] || die "artifact $OUT/$f is missing or empty"; done
[ -f "$OUT/conns.txt" ] || die "artifact $OUT/conns.txt is missing"
