#!/usr/bin/env bash
# Creates the self-signed code signing certificate that release bottles of bliq.app are signed
# with (`.github/workflows/release.yml`, secrets SIGNING_CERT_P12 and SIGNING_CERT_PASSWORD).
#
# Why: macOS keys privacy permissions (App Management, Full Disk Access, Automation, ...) to the
# signature's designated requirement. An ad-hoc signature pins the cdhash, so every new version
# loses them; a signature from one long-lived certificate keeps them across upgrades. Gatekeeper
# does not trust a self-signed certificate, which does not matter here: Homebrew installs carry no
# quarantine flag.
#
# A new certificate resets those permissions once for every user, hence 10 years of validity and
# no overwrite. The certificate is an end entity (CA:false) limited to code signing. The
# password-protected .p12 (git-ignored `secrets/` by default) is the only copy of the private key.
#
# Usage: scripts/create-dev-cert.sh [path.p12]
set -euo pipefail

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
P12="${1:-$ROOT_DIR/secrets/bliq-dev.p12}"
CN="bliq Dev"

if [[ -e "$P12" ]]; then
    echo "$P12 already exists; not overwriting it" >&2
    exit 1
fi

# Asked, never defaulted or printed: a known password makes a copied .p12 worthless as a secret.
read -rsp 'Password for the .p12: ' pass
echo
read -rsp 'Same password again: ' again
echo
if [[ -z "$pass" ]]; then
    echo "An empty password is not allowed." >&2
    exit 1
fi
if [[ "$pass" != "$again" ]]; then
    echo "The passwords differ." >&2
    exit 1
fi

umask 077
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

cat > "$WORK/openssl.cnf" <<EOF
[req]
distinguished_name = dn
prompt = no
x509_extensions = ext
[dn]
CN = $CN
[ext]
basicConstraints = critical, CA:false
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
subjectKeyIdentifier = hash
EOF

# The base system's LibreSSL on purpose: its .p12 encryption is the one `security import` reads on
# every macOS version (OpenSSL 3 defaults to AES/PBKDF2, which older macOS rejects).
/usr/bin/openssl req -x509 -newkey rsa:4096 -nodes -days 3650 -config "$WORK/openssl.cnf" \
    -keyout "$WORK/key.pem" -out "$WORK/cert.pem" 2>/dev/null
mkdir -p "$(dirname -- "$P12")"
BLIQ_P12_PASS="$pass" /usr/bin/openssl pkcs12 -export -name "$CN" \
    -inkey "$WORK/key.pem" -in "$WORK/cert.pem" -passout env:BLIQ_P12_PASS -out "$P12"

/usr/bin/openssl x509 -in "$WORK/cert.pem" -noout -subject -enddate -fingerprint -sha256
cat <<EOF

Created $P12. Back it up somewhere safe, then store it as the release secrets:
  base64 -i "$P12" | gh secret set SIGNING_CERT_P12 --repo PixCZ/bliq
  gh secret set SIGNING_CERT_PASSWORD --repo PixCZ/bliq
EOF
