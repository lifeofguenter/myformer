#!/usr/bin/env bash
# Rebuilds the test MySQL's certificates: a CA, the server's certificate for
# 127.0.0.1 and localhost, and a client certificate, all signed by the CA.
# Test keys: nothing but the tests trusts the CA, and its key is not kept.

set -euo pipefail

cd "$(dirname "$0")"
work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT
days=36500

key() {
  openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$1"
}

key "${work}/ca-key.pem"
openssl req -x509 -new -key "${work}/ca-key.pem" -out ca.pem -days "${days}" \
  -subj '/CN=myformer test CA' \
  -addext 'basicConstraints=critical,CA:TRUE' \
  -addext 'keyUsage=critical,keyCertSign,cRLSign'

# name, subject, extensions
leaf() {
  key "$1-key.pem"
  openssl req -new -key "$1-key.pem" -out "${work}/$1.csr" -subj "/CN=$2"
  printf '%s\n' "$3" > "${work}/$1.ext"
  openssl x509 -req -in "${work}/$1.csr" -CA ca.pem -CAkey "${work}/ca-key.pem" \
    -set_serial "0x$(openssl rand -hex 16)" -days "${days}" \
    -extfile "${work}/$1.ext" -out "$1-cert.pem" 2> /dev/null
}

leaf server localhost 'basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1'
leaf client myformer 'basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature
extendedKeyUsage=clientAuth'

# mysqld runs as another user than the one who owns the files.
chmod 644 ./*.pem
