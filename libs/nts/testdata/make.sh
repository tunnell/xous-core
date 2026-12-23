#!/bin/sh
# Makes the certificates of the tests, all for one key. The dates are fixed; the tests choose the time.
set -e
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export OPENSSL_CONF=/dev/null

key() { openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -outform "$2" -out "$1"; }
issue() { # name, issuer, extensions, first and last day
    openssl req -new -key "$work/$1.pem" -subj "/CN=nts test $1" -out "$work/$1.csr"
    printf '%b' "$3" > "$work/ext"
    if [ "$2" = "$1" ]; then by="-signkey $work/$1.pem"; else by="-CA $work/$2.crt -CAkey $work/$2.pem"; fi
    openssl x509 -req -in "$work/$1.csr" $by -extfile "$work/ext" \
        -not_before "$4"000000Z -not_after "$5"000000Z -out "$work/$1.crt"
    openssl x509 -in "$work/$1.crt" -outform DER -out "$1.der"
}

ca='basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign\nsubjectKeyIdentifier=hash\n'
for name in root unknown-root intermediate leaf wrong; do key "$work/$name.pem" PEM; done
cp "$work/leaf.pem" "$work/other-name.pem"
issue root root "$ca" 20200101 20600101
issue unknown-root unknown-root "$ca" 20200101 20600101
issue intermediate root "$ca" 20200101 20600101
issue leaf intermediate 'subjectAltName=DNS:localhost\n' 20260101 20400101
issue other-name intermediate 'subjectAltName=DNS:other.test\n' 20260101 20400101
openssl pkcs8 -topk8 -nocrypt -in "$work/leaf.pem" -outform DER -out leaf.key.der
openssl pkcs8 -topk8 -nocrypt -in "$work/wrong.pem" -outform DER -out wrong.key.der
chmod 644 leaf.key.der wrong.key.der
