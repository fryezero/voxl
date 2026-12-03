#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_DIR="/Applications/Voxl.app"
CERT_NAME="${VOXL_SIGN_IDENTITY:-Voxl Local Signing}"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"

ensure_local_signing_cert() {
    local sha1
    sha1=$(security find-identity -p codesigning "$KEYCHAIN" 2>/dev/null \
        | awk -v name="$CERT_NAME" '$0 ~ name { print $2; exit }')
    if [[ -n "$sha1" ]]; then
        echo "$sha1"
        return 0
    fi

    echo "Creating persistent local Code Signing certificate '$CERT_NAME' in login keychain..." >&2
    local tmp
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' RETURN

    cat > "$tmp/cert.cnf" <<EOF
[ req ]
distinguished_name = req_dn
x509_extensions = v3_codesign
prompt = no

[ req_dn ]
CN = $CERT_NAME

[ v3_codesign ]
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
basicConstraints = critical, CA:false
subjectKeyIdentifier = hash
EOF

    openssl req -x509 -newkey rsa:2048 -nodes \
        -keyout "$tmp/key.pem" \
        -out "$tmp/cert.pem" \
        -days 3650 \
        -config "$tmp/cert.cnf" >/dev/null 2>&1

    # macOS `security import` needs legacy PKCS#12 encryption on OpenSSL 3; LibreSSL works natively.
    openssl pkcs12 -export \
        -inkey "$tmp/key.pem" \
        -in "$tmp/cert.pem" \
        -out "$tmp/cert.p12" \
        -passout pass:voxl-local >/dev/null 2>&1

    security import "$tmp/cert.p12" \
        -k "$KEYCHAIN" \
        -P "voxl-local" \
        -T /usr/bin/codesign >/dev/null 2>&1 || true

    sha1=$(security find-identity -p codesigning "$KEYCHAIN" 2>/dev/null \
        | awk -v name="$CERT_NAME" '$0 ~ name { print $2; exit }')
    echo "$sha1"
}

cd "$ROOT"
echo "Building voxl release binary..."
cargo build --release

VERSION=$(awk -F'"' '/^version = / { print $2; exit }' "$ROOT/Cargo.toml")
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"
cp "$ROOT/target/release/voxl" "$APP_DIR/Contents/MacOS/voxl"

cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>voxl</string>
    <key>CFBundleIdentifier</key>
    <string>com.tembo.voxl</string>
    <key>CFBundleName</key>
    <string>Voxl</string>
    <key>CFBundleDisplayName</key>
    <string>Voxl</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>LSUIElement</key>
    <true/>
</dict>
</plist>
EOF

SIGN_ID=$(ensure_local_signing_cert || true)
if [[ -n "$SIGN_ID" ]]; then
    echo "Signing $APP_DIR with persistent certificate '$CERT_NAME' ($SIGN_ID)..."
    codesign --force --deep --sign "$SIGN_ID" "$APP_DIR"
else
    echo "Falling back to ad-hoc signing for $APP_DIR..."
    codesign --force --deep --sign - "$APP_DIR"
fi

ln -sf "$APP_DIR/Contents/MacOS/voxl" /opt/homebrew/bin/voxl
echo "Installed $APP_DIR ($(/opt/homebrew/bin/voxl --version))"
codesign -dvv "$APP_DIR" 2>&1 | grep -E 'Identifier=|Authority=|Signature=' || true
