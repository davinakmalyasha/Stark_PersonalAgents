#!/usr/bin/env bash
# Stark Rune macOS app bundle + DMG.
#
#   bash packaging/package-macos.sh [--stage-only]
#
# Layout:
#   Stark.app/Contents/MacOS/Stark                  launcher/supervisor
#   Stark.app/Contents/Resources/current.json
#   Stark.app/Contents/Resources/app/<version>/     UI + server
#   Stark.app/Contents/Resources/models/            optional voice models
#
# Signing: MACOS_SIGN_IDENTITY (Developer ID Application identity). Without
# it the bundle is ad-hoc signed. Notarization runs only when APPLE_ID,
# APPLE_TEAM_ID and APPLE_APP_PASSWORD are all set.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DESKTOP="$ROOT/desktop-rune"
VERSION="$(grep '^version' "$DESKTOP/Cargo.toml" | head -1 | cut -d'"' -f2)"
ARCH="$(uname -m)"
DIST="$DESKTOP/dist"
APP="$DIST/Stark.app"
CONTENTS="$APP/Contents"
MACOS="$CONTENTS/MacOS"
RESOURCES="$CONTENTS/Resources"
TARGET_DIR="${CARGO_TARGET_DIR:-$DESKTOP/target}"
IDENTITY="${MACOS_SIGN_IDENTITY:--}"

if [ "$(uname -s)" != "Darwin" ]; then
  echo "package-macos.sh must run on macOS" >&2
  exit 1
fi

if [ "${1:-}" != "--stage-only" ]; then
  cargo build --manifest-path "$DESKTOP/Cargo.toml" \
    -p stark-rune-app --features rune-real,macos-desktop --release
  cargo build --manifest-path "$DESKTOP/Cargo.toml" -p stark-launcher --release
  cargo build --manifest-path "$ROOT/backend-rs/Cargo.toml" -p stark-server \
    --features voice-stt --release
fi

APP_BIN="$TARGET_DIR/release/stark-rune"
LAUNCHER_BIN="$TARGET_DIR/release/stark-launcher"
SERVER_BIN="${STARK_SERVER_BIN:-$ROOT/backend-rs/target/release/stark-server}"
[ -f "$SERVER_BIN" ] || SERVER_BIN="$TARGET_DIR/release/stark-server"
[ -f "$APP_BIN" ] || { echo "missing $APP_BIN" >&2; exit 1; }
[ -f "$LAUNCHER_BIN" ] || { echo "missing $LAUNCHER_BIN" >&2; exit 1; }
[ -f "$SERVER_BIN" ] || {
  echo "stark-server not found; set STARK_SERVER_BIN or build backend-rs" >&2
  exit 1
}

rm -rf "$APP"
mkdir -p "$MACOS" "$RESOURCES/app/$VERSION"

cp "$LAUNCHER_BIN" "$MACOS/Stark"
cp "$APP_BIN" "$RESOURCES/app/$VERSION/stark-rune"
cp "$SERVER_BIN" "$RESOURCES/app/$VERSION/stark-server"
chmod +x "$MACOS/Stark" "$RESOURCES/app/$VERSION/stark-rune" "$RESOURCES/app/$VERSION/stark-server"
"$RESOURCES/app/$VERSION/stark-rune" --version > "$RESOURCES/app/$VERSION/VERSION.txt"
printf '{\n  "version": "%s",\n  "previous": null\n}\n' "$VERSION" > "$RESOURCES/current.json"

if [ -n "${STARK_MODELS_DIR:-}" ] && [ -d "$STARK_MODELS_DIR" ]; then
  mkdir -p "$RESOURCES/models"
  cp -R "$STARK_MODELS_DIR/." "$RESOURCES/models/"
fi

mkdir -p "$RESOURCES/licenses"
for license in POCKET_TTS_LICENSE PARAKEET_LICENSE THIRD_PARTY_VOICE.md; do
  if [ -f "$ROOT/backend-rs/crates/stark-voice/$license" ]; then
    cp "$ROOT/backend-rs/crates/stark-voice/$license" "$RESOURCES/licenses/$license"
  fi
done

# .icns from the same 512 px mark the other packages use.
ICONSET="$DIST/Stark.iconset"
rm -rf "$ICONSET"
mkdir -p "$ICONSET"
SOURCE_ICON="$DESKTOP/assets/stark-icon.png"
for spec in "16 16x16" "32 16x16@2x" "32 32x32" "64 32x32@2x" \
  "128 128x128" "256 128x128@2x" "256 256x256" "512 256x256@2x" \
  "512 512x512" "1024 512x512@2x"; do
  set -- $spec
  sips -z "$1" "$1" "$SOURCE_ICON" --out "$ICONSET/icon_$2.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$RESOURCES/Stark.icns"
rm -rf "$ICONSET"

sed "s|@VERSION@|$VERSION|g" "$DESKTOP/packaging/Info.plist.in" > "$CONTENTS/Info.plist"

sign() {
  codesign --force --options runtime \
    --entitlements "$DESKTOP/packaging/stark.entitlements" \
    --sign "$IDENTITY" "$1"
}
sign "$RESOURCES/app/$VERSION/stark-server"
sign "$RESOURCES/app/$VERSION/stark-rune"
sign "$MACOS/Stark"
sign "$APP"
codesign --verify --deep --strict "$APP"

ZIP="$DIST/StarkRune-$VERSION-macos-$ARCH.zip"
rm -f "$ZIP"
ditto -c -k --keepParent "$APP" "$ZIP"

if [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ] && [ -n "${APPLE_APP_PASSWORD:-}" ]; then
  echo "==> notarize"
  xcrun notarytool submit "$ZIP" \
    --apple-id "$APPLE_ID" \
    --team-id "$APPLE_TEAM_ID" \
    --password "$APPLE_APP_PASSWORD" \
    --wait
  xcrun stapler staple "$APP"
fi

DMG="$DIST/StarkRune-$VERSION-macos-$ARCH.dmg"
rm -f "$DMG"
hdiutil create -volname "Stark" -srcfolder "$APP" -ov -format UDZO "$DMG" >/dev/null
(cd "$DIST" && shasum -a 256 "$DMG" > "$(basename "$DMG").sha256")

echo "--- bundle ---"
find "$APP" -maxdepth 4 -type f | sort
ls -lh "$ZIP" "$DMG"
echo "PACKAGE_OK"
