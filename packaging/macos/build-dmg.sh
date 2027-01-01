#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "Usage: $0 <stage_dir> <output_dmg> <version>" >&2
  exit 1
fi

STAGE_DIR="$1"
OUTPUT_DMG="$2"
VERSION="$3"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ICON_SRC="$REPO_ROOT/crates/vieneu-desktop/assets/icon-512.png"
PLIST_TEMPLATE="$REPO_ROOT/packaging/macos/Info.plist"

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

APP_DIR="$WORK_DIR/dmg-root/VieNeu TTS Rust.app"
mkdir -p \
  "$APP_DIR/Contents/MacOS" \
  "$APP_DIR/Contents/Frameworks" \
  "$APP_DIR/Contents/Resources/assets"

# Keep Contents/MacOS strictly for the Mach-O executable (required by codesign --strict)
cp "$STAGE_DIR/vieneu-studio" "$APP_DIR/Contents/MacOS/vieneu-studio"
if [ -d "$STAGE_DIR/runtime" ]; then
  cp -RP "$STAGE_DIR/runtime/." "$APP_DIR/Contents/Frameworks/"
fi
if [ -d "$STAGE_DIR/assets" ]; then
  cp -RP "$STAGE_DIR/assets/." "$APP_DIR/Contents/Resources/assets/"
fi

SHORT_VERSION="$VERSION"
BUNDLE_VERSION="$(echo "$VERSION" | sed -E 's/-.*$//' | sed -E 's/[^0-9.]//g')"
if [ -z "$BUNDLE_VERSION" ]; then
  BUNDLE_VERSION="0.2.9"
fi
sed \
  -e "s/__SHORT_VERSION__/${SHORT_VERSION}/g" \
  -e "s/__BUNDLE_VERSION__/${BUNDLE_VERSION}/g" \
  "$PLIST_TEMPLATE" > "$APP_DIR/Contents/Info.plist"

# Build AppIcon.icns from icon-512.png using macOS sips + iconutil
ICONSET="$WORK_DIR/AppIcon.iconset"
mkdir -p "$ICONSET"
sips -z 16 16     "$ICON_SRC" --out "$ICONSET/icon_16x16.png" >/dev/null
sips -z 32 32     "$ICON_SRC" --out "$ICONSET/icon_16x16@2x.png" >/dev/null
sips -z 32 32     "$ICON_SRC" --out "$ICONSET/icon_32x32.png" >/dev/null
sips -z 64 64     "$ICON_SRC" --out "$ICONSET/icon_32x32@2x.png" >/dev/null
sips -z 128 128   "$ICON_SRC" --out "$ICONSET/icon_128x128.png" >/dev/null
sips -z 256 256   "$ICON_SRC" --out "$ICONSET/icon_128x128@2x.png" >/dev/null
sips -z 256 256   "$ICON_SRC" --out "$ICONSET/icon_256x256.png" >/dev/null
sips -z 512 512   "$ICON_SRC" --out "$ICONSET/icon_256x256@2x.png" >/dev/null
cp "$ICON_SRC" "$ICONSET/icon_512x512.png"
sips -z 1024 1024 "$ICON_SRC" --out "$ICONSET/icon_512x512@2x.png" >/dev/null
iconutil -c icns "$ICONSET" -o "$APP_DIR/Contents/Resources/AppIcon.icns"

# Normalize POSIX permissions so non-admin users can launch cleanly
find "$APP_DIR" -type d -exec chmod 755 {} \;
find "$APP_DIR/Contents/Resources" -type f -exec chmod 644 {} \;
chmod 644 "$APP_DIR/Contents/Info.plist"
find "$APP_DIR/Contents/Frameworks" -type f -name "*.dylib" -exec chmod 755 {} \;
chmod 755 "$APP_DIR/Contents/MacOS/vieneu-studio"

# Strip stray extended attributes / resource forks before signing
xattr -cr "$APP_DIR" || true

# Sign inside-out (avoid --options runtime without Apple notarization so WKWebView JIT,
# WebAudio getUserMedia, and dlopen work reliably on consumer Macs).
find "$APP_DIR/Contents/Frameworks" -type f -name "*.dylib" -exec codesign --force --sign - {} \;
codesign --force --sign - "$APP_DIR/Contents/MacOS/vieneu-studio"
codesign --force --sign - "$APP_DIR"

# Strictly verify bundle signature right inside CI
codesign --verify --deep --strict --verbose=2 "$APP_DIR"

ln -s /Applications "$WORK_DIR/dmg-root/Applications"
mkdir -p "$(dirname "$OUTPUT_DMG")"
hdiutil create -volname "VieNeu TTS Rust" -srcfolder "$WORK_DIR/dmg-root" -ov -format UDZO "$OUTPUT_DMG"
echo "Created $OUTPUT_DMG"
