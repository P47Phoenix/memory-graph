#!/usr/bin/env sh
# Regenerate the TLS test fixtures under testdata/tls/ (ADR 0016 D10).
#
# rcgen cannot sign without ring or aws-lc (both refused by the pure-Rust
# gate), so the fixtures are checked in and this script is the record of how
# they were made. It needs OpenSSL 3.4 or later (for -not_before/-not_after;
# Git for Windows ships one at /usr/bin/openssl).
#
# Every key here is a TEST-ONLY key, public in this repository: the file
# names say so. Never use them for anything else.
#
#   ca-p256.crt         ECDSA P-256 CA (100 years)
#   server-p256.crt     its leaf: SAN localhost, 127.0.0.1; serverAuth + clientAuth
#                       (cluster nodes present it as their client identity)
#   server2-p256.crt    a second leaf of the same CA (CN differs: the reload test)
#   client-p256.crt     a client leaf of the same CA (clientAuth; the mTLS tests)
#   expired-p256.crt    a leaf of the same CA that expired in 2020
#   rsa.crt             an RSA-2048 leaf of the same CA (refused: rustls-pure)
#   ca-ed25519.crt      an Ed25519 CA, and server-ed25519.crt its leaf
#   other-ca.crt        an unrelated P-256 CA ("wrong CA" tests), and
#   other-client.crt    a client leaf it signed (refused by --tls-client-ca)
#   rsa-int.crt         an RSA intermediate CA under ca-p256; leaf-under-rsa.crt a
#                       P-256 leaf it signed, chain-rsa-int.crt the two (leaf
#                       first): a non-RSA leaf whose chain is refused
#   p256-int.crt        a P-256 intermediate CA signed by rsa-int; leaf-under-p256-int.crt
#                       a P-256 leaf it signed (ECDSA signature, so the leaf itself is
#                       clean), chain-rsa-mid.crt the three (leaf first): only the
#                       chain check ("certificate 2 of the chain") refuses it (#397)
set -eu
OPENSSL=${OPENSSL:-openssl}
DIR=${1:-"$(dirname "$0")/../testdata/tls"}
mkdir -p "$DIR"
cd "$DIR"
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
DAYS=36500

key() { # name algorithm
  case "$2" in
    p256) "$OPENSSL" genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$1.TEST-ONLY.key" ;;
    ed25519) "$OPENSSL" genpkey -algorithm ED25519 -out "$1.TEST-ONLY.key" ;;
    rsa) "$OPENSSL" genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$1.TEST-ONLY.key" ;;
  esac
}

ca() { # name algorithm cn
  key "$1" "$2"
  "$OPENSSL" req -new -x509 -key "$1.TEST-ONLY.key" -out "$1.crt" -days "$DAYS" \
    -subj "/CN=$3" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign"
}

leaf() { # name algorithm ca cn eku [validity args...]
  name=$1 alg=$2 issuer=$3 cn=$4 eku=$5
  shift 5
  key "$name" "$alg"
  cat >"$T/ext.cnf" <<EOF
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=$eku
subjectAltName=DNS:localhost,IP:127.0.0.1
EOF
  "$OPENSSL" req -new -key "$name.TEST-ONLY.key" -subj "/CN=$cn" -out "$T/$name.csr"
  "$OPENSSL" x509 -req -in "$T/$name.csr" -CA "$issuer.crt" -CAkey "$issuer.TEST-ONLY.key" \
    -CAcreateserial -CAserial "$T/$issuer.srl" -extfile "$T/ext.cnf" -out "$name.crt" "$@"
}

sub_ca() { # name algorithm issuer cn: an intermediate CA
  key "$1" "$2"
  printf 'basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n' >"$T/ca.cnf"
  "$OPENSSL" req -new -key "$1.TEST-ONLY.key" -subj "/CN=$4" -out "$T/$1.csr"
  "$OPENSSL" x509 -req -in "$T/$1.csr" -CA "$3.crt" -CAkey "$3.TEST-ONLY.key" \
    -CAcreateserial -CAserial "$T/$3.srl" -extfile "$T/ca.cnf" -out "$1.crt" -days "$DAYS"
}

ca ca-p256 p256 "memory-graph test CA (P-256)"
leaf server-p256 p256 ca-p256 "memory-graph test server" serverAuth,clientAuth -days "$DAYS"
leaf server2-p256 p256 ca-p256 "memory-graph test server 2" serverAuth,clientAuth -days "$DAYS"
leaf client-p256 p256 ca-p256 "memory-graph test client" clientAuth -days "$DAYS"
leaf expired-p256 p256 ca-p256 "memory-graph expired server" serverAuth,clientAuth \
  -not_before 20200101000000Z -not_after 20200102000000Z
leaf rsa rsa ca-p256 "memory-graph RSA server" serverAuth,clientAuth -days "$DAYS"
ca ca-ed25519 ed25519 "memory-graph test CA (Ed25519)"
leaf server-ed25519 ed25519 ca-ed25519 "memory-graph test server (Ed25519)" serverAuth,clientAuth -days "$DAYS"
ca other-ca p256 "memory-graph unrelated test CA"
leaf other-client p256 other-ca "memory-graph foreign client" clientAuth -days "$DAYS"
sub_ca rsa-int rsa ca-p256 "memory-graph RSA intermediate CA"
leaf leaf-under-rsa p256 rsa-int "memory-graph server under an RSA CA" serverAuth,clientAuth -days "$DAYS"
cat leaf-under-rsa.crt rsa-int.crt >chain-rsa-int.crt
sub_ca p256-int p256 rsa-int "memory-graph P-256 intermediate under an RSA CA"
leaf leaf-under-p256-int p256 p256-int "memory-graph server under a P-256 CA under an RSA CA" serverAuth,clientAuth -days "$DAYS"
cat leaf-under-p256-int.crt p256-int.crt rsa-int.crt >chain-rsa-mid.crt
echo "fixtures written to $DIR"
