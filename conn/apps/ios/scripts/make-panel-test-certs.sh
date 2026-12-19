#!/usr/bin/env bash
# Regenerates the synthetic TLS fixtures ConnTests/PanelBridgeTests serves panels with:
#
# - panel-test-fleet-root-ca.pem: a test-only "Fleet Root CA". The ConnTests scheme pre-action
#   (scripts/install-panel-test-root-ca.sh) installs it as a trusted root in the test simulator.
# - panel-test-leaf.p12: localhost / 127.0.0.1 server identity that CA signs.
# - panel-test-untrusted-leaf.p12: the same names signed by a CA that is never installed, so a
#   panel served with it must fail WebKit's certificate evaluation.
#
# The CA private keys are discarded; nothing here is a real credential. The leaf is valid for
# 820 days (iOS rejects TLS server certificates valid for more than 825 days): rerun this script
# from conn/ when PanelBridgeTests reports the leaf expired.
set -euo pipefail

OUT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/ConnTests/Fixtures"
PASS="conn-panel-test"
mkdir -p "$OUT"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

make_chain() { # name, CA common name, output p12
  local name="$1" ca_cn="$2" p12="$3"
  openssl req -x509 -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -sha256 -days 7300 \
    -subj "/O=Conn Tests/CN=$ca_cn" -keyout "$WORK/$name-ca.key" -out "$WORK/$name-ca.pem" \
    -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -addext "subjectKeyIdentifier=hash" 2>/dev/null
  openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -sha256 \
    -subj "/O=Conn Tests/CN=localhost" -keyout "$WORK/$name-leaf.key" -out "$WORK/$name-leaf.csr" 2>/dev/null
  cat >"$WORK/$name-leaf.ext" <<'EXT'
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1
subjectKeyIdentifier=hash
authorityKeyIdentifier=keyid
EXT
  openssl x509 -req -in "$WORK/$name-leaf.csr" -CA "$WORK/$name-ca.pem" -CAkey "$WORK/$name-ca.key" \
    -CAcreateserial -sha256 -days 820 -extfile "$WORK/$name-leaf.ext" -out "$WORK/$name-leaf.pem" 2>/dev/null
  openssl pkcs12 -export -inkey "$WORK/$name-leaf.key" -in "$WORK/$name-leaf.pem" -certfile "$WORK/$name-ca.pem" \
    -name "Conn panel test $name" -passout "pass:$PASS" \
    -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1 -out "$p12"
}

make_chain trusted "Conn Panel Test Fleet Root CA" "$OUT/panel-test-leaf.p12"
cp "$WORK/trusted-ca.pem" "$OUT/panel-test-fleet-root-ca.pem"
make_chain untrusted "Conn Panel Test Untrusted CA" "$OUT/panel-test-untrusted-leaf.p12"
echo "Wrote $OUT"
