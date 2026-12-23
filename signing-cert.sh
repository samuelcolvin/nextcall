#!/bin/bash
set -euo pipefail

# Creates a self-signed code signing certificate in the login keychain, for
# build.sh. Run it once per Mac, via `make signing-cert`. Without a certificate
# macOS sees every build as a new app and forgets its permissions.
#
# Nothing is added to the trusted certificates: signing doesn't need that, and it
# means the certificate can't be used to make other software look legitimate.
# To undo, delete "Nextcall Local Signing" in Keychain Access.

NAME="Nextcall Local Signing"

if security find-identity -p codesigning | grep -q "\"$NAME\""; then
    echo "\"$NAME\" already exists, nothing to do"
    exit 0
fi

DIR=$(mktemp -d)
trap 'rm -rf "$DIR"' EXIT

cat > "$DIR/cert.conf" <<EOF
[req]
distinguished_name = name
x509_extensions = extensions
prompt = no
[name]
CN = $NAME
[extensions]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF

# the system's LibreSSL: newer OpenSSLs write a .p12 the keychain can't read
/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 7300 -config "$DIR/cert.conf" \
    -keyout "$DIR/key.pem" -out "$DIR/cert.pem" 2>/dev/null
# the password only protects the file until it's imported and deleted
PASSWORD=$(/usr/bin/openssl rand -hex 16)
export PASSWORD
/usr/bin/openssl pkcs12 -export -inkey "$DIR/key.pem" -in "$DIR/cert.pem" -name "$NAME" \
    -out "$DIR/identity.p12" -passout env:PASSWORD
# -T lets codesign use the key; macOS may still ask once, choose "Always Allow"
security import "$DIR/identity.p12" -P "$PASSWORD" -T /usr/bin/codesign

echo "Created \"$NAME\". Now run 'make install', and allow the permissions once more."
