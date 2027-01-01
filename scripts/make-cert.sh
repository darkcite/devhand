#!/bin/zsh
# Creates a self-signed code-signing certificate in the login keychain.
# macOS ties folder permissions to the code signature. With one fixed
# certificate the permissions survive updates of devhand.
set -euo pipefail

name=${1:-devhand-local}
keychain=~/Library/Keychains/login.keychain-db

if security find-certificate -c "$name" "$keychain" >/dev/null 2>&1; then
  exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
chmod 700 "$tmp"
pass=$(/usr/bin/openssl rand -hex 24)

/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 7300 -subj "/CN=$name" \
  -addext "basicConstraints=critical,CA:false" \
  -addext "keyUsage=critical,digitalSignature" \
  -addext "extendedKeyUsage=critical,codeSigning" \
  -keyout "$tmp/key.pem" -out "$tmp/cert.pem" 2>/dev/null
/usr/bin/openssl pkcs12 -export -name "$name" -inkey "$tmp/key.pem" -in "$tmp/cert.pem" \
  -out "$tmp/id.p12" -passout "pass:$pass"

# -x: the private key cannot be exported again. -T: codesign may use it.
security import "$tmp/id.p12" -k "$keychain" -P "$pass" -x -T /usr/bin/codesign >/dev/null
echo "Created the code-signing certificate $name in your login keychain."
