#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "Usage: $0 <stage_dir> <output_deb> <version>" >&2
  exit 1
fi

STAGE_DIR="$1"
OUTPUT_DEB="$2"
VERSION="$3"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ICON_PNG="$REPO_ROOT/crates/vieneu-desktop/assets/icon-256.png"
ICON_SVG="$REPO_ROOT/crates/vieneu-desktop/ui/favicon.svg"

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

PKG_DIR="$WORK_DIR/pkg"
mkdir -p \
  "$PKG_DIR/DEBIAN" \
  "$PKG_DIR/usr/lib/vieneu-studio/runtime" \
  "$PKG_DIR/usr/lib/vieneu-studio/assets" \
  "$PKG_DIR/usr/bin" \
  "$PKG_DIR/usr/share/applications" \
  "$PKG_DIR/usr/share/icons/hicolor/256x256/apps" \
  "$PKG_DIR/usr/share/icons/hicolor/scalable/apps"

cp "$STAGE_DIR/vieneu-studio" "$PKG_DIR/usr/lib/vieneu-studio/vieneu-studio"
chmod 755 "$PKG_DIR/usr/lib/vieneu-studio/vieneu-studio"
if [ -d "$STAGE_DIR/runtime" ]; then
  cp -RP "$STAGE_DIR/runtime/." "$PKG_DIR/usr/lib/vieneu-studio/runtime/"
fi
if [ -d "$STAGE_DIR/assets" ]; then
  cp -RP "$STAGE_DIR/assets/." "$PKG_DIR/usr/lib/vieneu-studio/assets/"
fi

ln -s "../lib/vieneu-studio/vieneu-studio" "$PKG_DIR/usr/bin/vieneu-studio"
cp "$ICON_PNG" "$PKG_DIR/usr/share/icons/hicolor/256x256/apps/vieneu-studio.png"
cp "$ICON_SVG" "$PKG_DIR/usr/share/icons/hicolor/scalable/apps/vieneu-studio.svg"

cat > "$PKG_DIR/usr/share/applications/vieneu-studio.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=VieNeu TTS Rust
Comment=Vietnamese Text-to-Speech & Voice Cloning Desktop App
Exec=vieneu-studio
Icon=vieneu-studio
Terminal=false
Categories=AudioVideo;Audio;
StartupNotify=true
EOF

DEB_VERSION="${VERSION/-/\~}"

cat > "$PKG_DIR/DEBIAN/control" <<EOF
Package: vieneu-studio
Version: ${DEB_VERSION}
Section: sound
Priority: optional
Architecture: amd64
Maintainer: VieNeu <https://github.com/vuisme/VieNeu-TTS-Rust>
Depends: libc6, libstdc++6, libgtk-3-0t64 | libgtk-3-0, libwebkit2gtk-4.1-0, libdbus-1-3
Recommends: ffmpeg
Description: VieNeu TTS Rust — Standalone Desktop Vietnamese TTS & Voice Cloning App
 Pure-Rust desktop application with preset Vietnamese voices, zero-shot voice
 cloning, and HuggingFace model management. Uses CPU by default and releases
 memory automatically after 20 seconds of inactivity.
EOF

# Normalize permissions so restrictive runner umasks never produce root-only dirs/files
find "$PKG_DIR" -type d -exec chmod 755 {} \;
find "$PKG_DIR/usr/share" "$PKG_DIR/usr/lib/vieneu-studio/assets" -type f -exec chmod 644 {} \;
find "$PKG_DIR/usr/lib/vieneu-studio/runtime" -type f -exec chmod 755 {} \;
chmod 755 "$PKG_DIR/usr/lib/vieneu-studio/vieneu-studio"
chmod 644 "$PKG_DIR/DEBIAN/control"

mkdir -p "$(dirname "$OUTPUT_DEB")"
dpkg-deb --build --root-owner-group "$PKG_DIR" "$OUTPUT_DEB"
echo "Created $OUTPUT_DEB"
