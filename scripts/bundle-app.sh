#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: scripts/bundle-app.sh [OPTIONS]

Build a macOS bliq.app bundle from the release binary and app icon.

Options:
  --binary <path>   Path to compiled bliq binary (default: builds target/release/bliq)
  --out <path>      Output .app bundle path (default: target/release/bliq.app)
  --version <ver>   Bundle version string (default: version from Cargo.toml)
  --install         Install the built bundle to /Applications/bliq.app
  --no-sign         Skip ad-hoc codesign
  -h, --help        Show this help message
EOF
}

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"

BINARY_PATH=""
OUT_APP=""
BUNDLE_VERSION=""
INSTALL_APP=0
SIGN_APP=1

while [[ $# -gt 0 ]]; do
    case "$1" in
        --binary)
            BINARY_PATH="${2:?missing value for --binary}"
            shift 2
            ;;
        --out)
            OUT_APP="${2:?missing value for --out}"
            shift 2
            ;;
        --version)
            BUNDLE_VERSION="${2:?missing value for --version}"
            shift 2
            ;;
        --install)
            INSTALL_APP=1
            shift
            ;;
        --no-sign)
            SIGN_APP=0
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

if [[ -z "$BUNDLE_VERSION" ]]; then
    BUNDLE_VERSION="$(awk -F'"' '/^version = "/ { print $2; exit }' "$ROOT_DIR/Cargo.toml")"
fi
if [[ -z "$BUNDLE_VERSION" ]]; then
    echo "Failed to determine version from Cargo.toml" >&2
    exit 1
fi

if [[ -z "$BINARY_PATH" ]]; then
    cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml"
    BINARY_PATH="$ROOT_DIR/target/release/bliq"
fi
if [[ ! -x "$BINARY_PATH" ]]; then
    echo "Binary not found or not executable: $BINARY_PATH" >&2
    exit 1
fi

if [[ -z "$OUT_APP" ]]; then
    OUT_APP="$ROOT_DIR/target/release/bliq.app"
fi

CONTENTS_DIR="$OUT_APP/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"

rm -rf "$OUT_APP"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"

cp "$BINARY_PATH" "$MACOS_DIR/bliq"
chmod 755 "$MACOS_DIR/bliq"

PNG_ICON="$ROOT_DIR/assets/AppIcon.png"
ICNS_ICON="$ROOT_DIR/assets/AppIcon.icns"

if [[ -f "$ICNS_ICON" && ( ! -f "$PNG_ICON" || ! "$PNG_ICON" -nt "$ICNS_ICON" ) ]]; then
    cp "$ICNS_ICON" "$RESOURCES_DIR/AppIcon.icns"
elif [[ -f "$PNG_ICON" ]]; then
    TMP_DIR="$(mktemp -d)"
    trap 'rm -rf "$TMP_DIR"' EXIT
    ICONSET_DIR="$TMP_DIR/AppIcon.iconset"
    mkdir -p "$ICONSET_DIR"
    sips -z 16 16     "$PNG_ICON" --out "$ICONSET_DIR/icon_16x16.png"      >/dev/null
    sips -z 32 32     "$PNG_ICON" --out "$ICONSET_DIR/icon_16x16@2x.png"   >/dev/null
    sips -z 32 32     "$PNG_ICON" --out "$ICONSET_DIR/icon_32x32.png"      >/dev/null
    sips -z 64 64     "$PNG_ICON" --out "$ICONSET_DIR/icon_32x32@2x.png"   >/dev/null
    sips -z 128 128   "$PNG_ICON" --out "$ICONSET_DIR/icon_128x128.png"    >/dev/null
    sips -z 256 256   "$PNG_ICON" --out "$ICONSET_DIR/icon_128x128@2x.png" >/dev/null
    sips -z 256 256   "$PNG_ICON" --out "$ICONSET_DIR/icon_256x256.png"    >/dev/null
    sips -z 512 512   "$PNG_ICON" --out "$ICONSET_DIR/icon_256x256@2x.png" >/dev/null
    sips -z 512 512   "$PNG_ICON" --out "$ICONSET_DIR/icon_512x512.png"    >/dev/null
    cp "$PNG_ICON"                      "$ICONSET_DIR/icon_512x512@2x.png"
    iconutil -c icns "$ICONSET_DIR" -o "$RESOURCES_DIR/AppIcon.icns"
else
    echo "Warning: neither $ICNS_ICON nor $PNG_ICON found; bundle will have no icon" >&2
fi

cat > "$CONTENTS_DIR/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>bliq</string>
    <key>CFBundleDisplayName</key>
    <string>bliq</string>
    <key>CFBundleIdentifier</key>
    <string>dev.bliq.terminal</string>
    <key>CFBundleVersion</key>
    <string>${BUNDLE_VERSION}</string>
    <key>CFBundleShortVersionString</key>
    <string>${BUNDLE_VERSION}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleExecutable</key>
    <string>bliq</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
EOF

if [[ "$SIGN_APP" -eq 1 ]]; then
    codesign --force --deep --sign - "$OUT_APP"
fi

echo "Built $OUT_APP (version $BUNDLE_VERSION)"

if [[ "$INSTALL_APP" -eq 1 ]]; then
    DEST_APP="/Applications/bliq.app"
    rm -rf "$DEST_APP"
    cp -R "$OUT_APP" "$DEST_APP"
    echo "Installed $DEST_APP"
fi
