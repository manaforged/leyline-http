pki_covers() {
  openssl x509 -inform DER -in "$1" -noout -text 2>/dev/null | grep -Eq "IP Address:${2//./\\.}(,|\$| )"
}

pki_issue() {
  local name=$1 san=$2 dir=$PKI_DIR
  openssl req -newkey rsa:2048 -nodes -subj "/CN=leyline-cmp-$name" \
    -keyout "$dir/$name-key.pem" -out "$dir/$name.csr" 2>/dev/null || return 1
  printf 'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=%s\n' "$san" > "$dir/$name.ext"
  openssl x509 -req -in "$dir/$name.csr" -CA "$dir/ca.pem" -CAkey "$dir/ca-key.pem" -CAcreateserial \
    -days "$PKI_DAYS" -extfile "$dir/$name.ext" -out "$dir/$name.pem" 2>/dev/null || return 1
  openssl x509 -in "$dir/$name.pem" -outform DER -out "$dir/$name.der" || return 1
  openssl pkcs8 -topk8 -nocrypt -in "$dir/$name-key.pem" -outform DER -out "$dir/$name-key.der"
}

pki_ensure() {
  local ip san need=(127.0.0.1 "$WAN_SERVER_IP" "$@")
  command -v openssl >/dev/null || { echo "pki: openssl is required" >&2; return 1; }
  if [ -n "${CMP_CA:-}" ]; then
    [ -n "${CMP_CERT:-}" ] && [ -n "${CMP_KEY:-}" ] || { echo "pki: CMP_CA is set, so CMP_CERT and CMP_KEY must be set too" >&2; return 1; }
    for ip in "${need[@]}"; do
      pki_covers "$CMP_CERT" "$ip" || { echo "pki: $CMP_CERT has no subjectAltName for $ip" >&2; return 1; }
    done
    PKI_SOURCE=supplied
    export CMP_CA CMP_CERT CMP_KEY
    return 0
  fi
  mkdir -p "$PKI_DIR"
  if [ ! -f "$PKI_DIR/ca.der" ] || ! openssl x509 -inform DER -in "$PKI_DIR/ca.der" -noout -checkend 86400 >/dev/null 2>&1; then
    openssl req -x509 -newkey rsa:2048 -nodes -days "$PKI_DAYS" -subj "/CN=leyline-cmp-ca" \
      -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" \
      -keyout "$PKI_DIR/ca-key.pem" -out "$PKI_DIR/ca.pem" 2>/dev/null || return 1
    openssl x509 -in "$PKI_DIR/ca.pem" -outform DER -out "$PKI_DIR/ca.der" || return 1
    rm -f "$PKI_DIR/server.der" "$PKI_DIR/wrongname.der"
  fi
  openssl x509 -inform DER -in "$PKI_DIR/server.der" -noout -checkend 86400 >/dev/null 2>&1 || rm -f "$PKI_DIR/server.der"
  san=DNS:localhost
  for ip in "${need[@]}"; do
    san="$san,IP:$ip"
    pki_covers "$PKI_DIR/server.der" "$ip" || rm -f "$PKI_DIR/server.der"
  done
  [ -f "$PKI_DIR/server.der" ] || pki_issue server "$san" || return 1
  [ -f "$PKI_DIR/wrongname.der" ] || pki_issue wrongname "IP:192.0.2.1" || return 1
  PKI_SOURCE=generated
  export CMP_CA=$PKI_DIR/ca.der CMP_CERT=$PKI_DIR/server.der CMP_KEY=$PKI_DIR/server-key.der
  export CMP_WRONG_CERT=$PKI_DIR/wrongname.der CMP_WRONG_KEY=$PKI_DIR/wrongname-key.der
}
