#!/usr/bin/env bash
set -uo pipefail
C=$(cd "$(dirname "$0")" && pwd); cd "$C"; ROOT=$(cd ../.. && pwd)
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
  (cd "$ROOT" && { find crates -type f -not -path '*/target/*' -not -path '*/deps/boringssl/*'; echo Cargo.lock; echo benches/comparison/leyline-client/Cargo.toml; echo benches/comparison/leyline-client/Cargo.lock; } | LC_ALL=C sort | tr '\n' '\0' | xargs -0 cat | sha256sum | cut -d' ' -f1)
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
SPIN=(); [ -n "${SERVER_CPUS:-}" ] && SPIN=(taskset -c "$SERVER_CPUS")
[ -n "${SERVER_NETNS:-}" ] && SPIN=(sudo -E ip netns exec "$SERVER_NETNS" sudo -E -u "$USER" "${SPIN[@]}")
CPIN=(); [ -n "${CLIENT_CPUS:-}" ] && CPIN=(taskset -c "$CLIENT_CPUS")

if [ "${BUILD:-1}" = 1 ]; then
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
OUT=$C/results/${TAG:-$(date -u +%F)-libs-$PROTO-$PROFILE-timeout-$TIMEOUT}; mkdir -p "$OUT"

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

"${SPIN[@]}" bin/server "${SERVER_ADDR:-127.0.0.1:0}" > "$OUT/server.log" 2>&1 & SRV=$!
trap 'kill $SRV 2>/dev/null' EXIT
for _ in $(seq 1 100); do U=$(grep -oE "https://[0-9.]+:[0-9]+/" "$OUT/server.log" | head -1); [ -n "$U" ] && break; sleep 0.1; done
[ -n "$U" ] || { echo "origin never listened" >&2; exit 1; }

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
CMP_LOG_HEADERS=1 CMP_LOG_PROTO=1 bin/server 127.0.0.1:0 > "$OUT/audit.log" 2>&1 & AUDIT=$!
for _ in $(seq 1 100); do A=$(grep -oE "https://[0-9.]+:[0-9]+/" "$OUT/audit.log" | head -1); [ -n "$A" ] && break; sleep 0.1; done
[ -n "$A" ] || { echo "audit origin never listened" >&2; exit 1; }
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
kill $AUDIT; wait $AUDIT 2>/dev/null
if [ "$PROFILE" = bare ]; then
  echo "all clients sent: $(paste -sd';' <<<"$WANT" | sed 's/;/; /g')" >> "$OUT/headers.txt"
else
  echo "name gate passed: $audit sent the same $(grep -c . <<<"$REF") header names as leyline $PROFILE: $(paste -sd' ' <<<"$REF")" >> "$OUT/headers.txt"
fi
cat "$OUT/headers.txt"

P=${U##*:}; P=${P%/}
: > "$OUT/conns.txt"
if [ "${MODE:-throughput}" != paced ] && [ "${SKIP_CONNS:-0}" != 1 ]; then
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
  CMP_CONNECTIONS=$2 timeout 900 "${CPIN[@]}" ${CMD[$1]} "${args[@]}" </dev/null >/dev/null 2>>"$OUT/stderr.$1" || return
  w1=$(date +%s%N)
  echo $((w1 - w0))
}

run() {
  local st=$OUT/stat.$$ w0 w1 args=("$U" 1 0 "$4" "$3")
  [ "$3" = 0 ] && args=("$U" "$4" 0 1 1)
  w0=$(date +%s%N)
  CMP_CONNECTIONS=$2 timeout 900 perf stat -x, -e instructions:u,task-clock -o "$st" "${CPIN[@]}" /usr/bin/time -f %M -o "$st.rss" ${CMD[$1]} "${args[@]}" </dev/null >/dev/null 2>>"$OUT/stderr.$1" || return
  w1=$(date +%s%N)
  [ -n "${r:-}" ] && echo "$r $name $1 $(tail -1 "$st.rss")" >> "$OUT/rss.txt"
  echo "$(grep instructions "$st" | cut -d, -f1) $(grep task-clock "$st" | cut -d, -f1) $((w1 - w0))"
}

: > "$OUT/rows.txt"
: > "$OUT/rss.txt"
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
  read -r t1 i1 < <(stat_sample); sleep "${IDLE_GATE_SAMPLE:-0.2}"
  read -r t2 i2 < <(stat_sample); dt=$((t2 - t1))
  [ "$dt" -gt 0 ] && echo $(( 100 * (dt - (i2 - i1)) / dt )) || echo 0
}
idle_gate() {
  [ -n "${IDLE_GATE:-}" ] || return 0
  local waited=0 start=$SECONDS
  until [ "$(busy_percent)" -lt "$IDLE_GATE" ]; do
    waited=$((SECONDS - start))
    [ "$waited" -ge "${IDLE_GATE_MAX:-1800}" ] && { echo "timeout $lib $name round $r" >> "$OUT/gate.log"; return 0; }
  done
  [ "$waited" -eq 0 ] || echo "waited $waited $lib $name round $r" >> "$OUT/gate.log"
}
calibrate() {
  local lib=$1 name=$2 conns=$3 streams=$4 limit=$5 m a b dt=0 mult next half
  half=$((limit / 2))
  if [ -n "${SIZED[$name.$lib]:-}" ]; then
    [ "${SIZED[$name.$lib]}" -gt "$limit" ] && SIZED[$name.$lib]=$limit
    return
  fi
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
  m=$(( m * ${TARGET_MS:-1000} * 1000000 / (dt > 0 ? dt : 1) ))
  [ "$m" -gt "$limit" ] && m=$limit
  SIZED[$name.$lib]=$(( m > 0 ? m : 1 ))
  [ -n "${SIZED_CACHE:-}" ] && echo "$name.$lib ${SIZED[$name.$lib]}" >> "$SIZED_CACHE"
}
paced() {
  local st=$OUT/stat.$$ line
  line=$(CMP_CONNECTIONS=$2 timeout 900 perf stat -x, -e task-clock -o "$st" "${CPIN[@]}" /usr/bin/time -f %M -o "$st.rss" ${CMD[$1]} "$U" paced "$4" "$PACED_SECONDS" "$3" </dev/null 2>>"$OUT/stderr.$1" | grep '^PACED ') || return
  field() { sed -n "s/.* $1=\([0-9.]*\).*/\1/p" <<<"$line"; }
  echo "$4 $PACED_SECONDS $(field completed) $(field rps) $(field corrected_p50_us) $(field corrected_p99_us) $(field corrected_p999_us) $(field service_p50_us) $(field service_p99_us) $(field service_p999_us) $(tail -1 "$st.rss") $(grep task-clock "$st" | cut -d, -f1)"
}
PACED_SECONDS=${PACED_SECONDS:-10}
if [ "${MODE:-throughput}" = paced ]; then
  for r in $(seq 1 "$R"); do
    for cell in $CELLS; do IFS=: read -r name conns workers rate <<<"$cell"
      order=$LIBS; (( r % 2 )) || order=$(tr " " "\n" <<<"$LIBS" | tac | tr "\n" " ")
      for lib in $order; do
        idle_gate
        row="$r $name $lib $(paced "$lib" "$conns" "$workers" "$rate")"
        [ "$(wc -w <<<"$row")" = 15 ] || { echo "$lib failed in paced round $r of $name; see $OUT/stderr.$lib" >&2; exit 1; }
        echo "$row" | tee -a "$OUT/rows.txt"
      done
    done
  done
else
declare -A DECIDED
for cell in $CELLS; do IFS=: read -r name conns streams n <<<"$cell"; [ "$name" = seq ] && streams=0
  for lib in $LIBS; do calibrate "$lib" "$name" "$conns" "$streams" $((n / ${DIV[$lib]:-1})); done
done
for r in $(seq 1 "$R"); do
  for cell in $CELLS; do IFS=: read -r name conns streams n <<<"$cell"; [ "$name" = seq ] && streams=0
    order=$LIBS; (( r % 2 )) || order=$(tr " " "\n" <<<"$LIBS" | tac | tr "\n" " ")
    for lib in $order; do
      [ -z "${DECIDED[$name.$lib]:-}" ] || continue
      m=${SIZED[$name.$lib]:-$((n / ${DIV[$lib]:-1}))}; [ "$streams" -gt 0 ] && m=$((m / streams * streams))
      [ "$m" -gt 0 ] || { echo "$name: $lib gets no requests per stream" >&2; exit 1; }
      idle_gate
      row="$r $name $lib $m $(run "$lib" "$conns" "$streams" "$m") $((2 * m)) $(run "$lib" "$conns" "$streams" $((2 * m)))"
      [ "$(wc -w <<<"$row")" = 11 ] || { echo "$lib failed in round $r of $name; see $OUT/stderr.$lib" >&2; exit 1; }
      echo "$row" | tee -a "$OUT/rows.txt"
      read -r -a f <<<"$row"
      SIZED[$name.$lib]=$(( m * ${TARGET_MS:-1000} * 1000000 / (f[10] - f[6] > 0 ? f[10] - f[6] : 1) ))
      [ "${SIZED[$name.$lib]}" -gt $((n / ${DIV[$lib]:-1})) ] && SIZED[$name.$lib]=$((n / ${DIV[$lib]:-1}))
      [ "${SIZED[$name.$lib]}" -ge "${streams:-1}" ] || SIZED[$name.$lib]=$(( streams > 0 ? streams : 1 ))
    done
  done
  if [ -n "${STOP_REF:-}" ]; then
    while read -r name lib; do [ -n "$name" ] && DECIDED[$name.$lib]=1; done < <(python3 "$C/libs-stop.py" "$OUT/rows.txt" "$STOP_REF")
  fi
done
fi

{
  echo "stop_ref ${STOP_REF:-none} stop_min_rounds ${STOP_MIN_ROUNDS:-3} stop_margin ${STOP_MARGIN:-0.05}"
  echo "date_utc $(date -u +%FT%TZ)"; echo "kernel $(uname -r)"; echo "loadavg_before $LOAD_BEFORE"; echo "loadavg_after $(cut -d' ' -f1-3 /proc/loadavg)"
  echo "governor $(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null)"
  echo "cpu $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs)"
  echo "server_cpus ${SERVER_CPUS:-any} client_cpus ${CLIENT_CPUS:-any}"
  echo "server_addr ${SERVER_ADDR:-127.0.0.1:0} netns ${SERVER_NETNS:-none} link $( [ -n "${SERVER_NETNS:-}" ] && tc qdisc show | grep netem | head -2 | paste -sd";" - || echo loopback)"
  if [ -f bin/leyline.source_hash ]; then
    echo "leyline_source_hash $(cat bin/leyline.source_hash)"
    [ "$(source_hash)" = "$(cat bin/leyline.source_hash)" ] || echo "leyline_source_hash_now $(source_hash) (tree changed after bin/leyline was built)"
  else
    echo "leyline_source_hash unknown (bin/leyline was not built by libs.sh)"
  fi
  [ -f "$C/SOURCE" ] && echo "leyline_commit $(paste -sd' ' "$C/SOURCE")"
  echo "profile $PROFILE"; echo "timeout $TIMEOUT"; echo "leyline_chrome $LCH"; echo "tls $CMP_TLS"
  if [ -n "${CMP_CA:-}" ]; then
    echo "certificate_verification trusted-ca"
    echo "ca_sha256 $(sha256sum "$CMP_CA" | cut -d' ' -f1)"
  else
    echo "certificate_verification disabled"
    echo "ca_sha256 none"
  fi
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
