#!/usr/bin/env bash
# Stark Rune release package for Linux x86_64.
#
# Produces:
#   dist/StarkRune-<version>-linux-x86_64/           relocatable install tree
#   dist/StarkRune-<version>-linux-x86_64.tar.gz     portable archive
#   dist/StarkRune-<version>-linux-x86_64.tar.gz.sha256
#
# The tree keeps the Windows layout so the launcher, current.json and the
# versioned app/ directory stay one implementation:
#   stark-rune                 launcher/supervisor
#   app/<version>/stark-rune   Rune UI
#   app/<version>/stark-server backend (CPU Parakeet)
#   models/                    optional shared voice models
#
#   bash packaging/package-linux.sh [--stage-only]
#
# Models are not downloaded here; run install-voice.sh (or pass
# STARK_MODELS_DIR) after installing.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DESKTOP="$ROOT/desktop-rune"
VERSION="$(grep '^version' "$DESKTOP/Cargo.toml" | head -1 | cut -d'"' -f2)"
ARCH="linux-x86_64"
DIST="$DESKTOP/dist"
STAGE="$DIST/StarkRune-$VERSION-$ARCH"
APP="$STAGE/app/$VERSION"
TARGET_DIR="${CARGO_TARGET_DIR:-$DESKTOP/target}"

if [ "$(uname -s)" != "Linux" ]; then
  echo "package-linux.sh must run on Linux (the binary is glibc-linked)" >&2
  exit 1
fi

if [ "${1:-}" != "--stage-only" ]; then
  cargo build --manifest-path "$DESKTOP/Cargo.toml" \
    -p stark-rune-app --features rune-real,linux-desktop --release
  cargo build --manifest-path "$DESKTOP/Cargo.toml" -p stark-launcher --release
  # CPU STT is the portable default. Add voice-stt-vulkan when the build host
  # has the Vulkan SDK (STARK_VULKAN=1), matching the Windows package.
  SERVER_FEATURES="voice-stt"
  if [ "${STARK_VULKAN:-0}" = "1" ]; then
    SERVER_FEATURES="$SERVER_FEATURES,voice-stt-vulkan"
  fi
  cargo build --manifest-path "$ROOT/backend-rs/Cargo.toml" -p stark-server \
    --features "$SERVER_FEATURES" --release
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

rm -rf "$STAGE"
mkdir -p "$APP"
cp "$LAUNCHER_BIN" "$STAGE/stark-rune"
cp "$APP_BIN" "$APP/stark-rune"
cp "$SERVER_BIN" "$APP/stark-server"
chmod +x "$STAGE/stark-rune" "$APP/stark-rune" "$APP/stark-server"
cp "$DESKTOP/assets/stark-icon.png" "$STAGE/stark.png"
cp "$DESKTOP/packaging/stark.desktop" "$STAGE/stark.desktop"
cp "$ROOT/scripts/install-voice-linux.sh" "$STAGE/install-voice.sh"
chmod +x "$STAGE/install-voice.sh"
printf '{\n  "version": "%s",\n  "previous": null\n}\n' "$VERSION" > "$STAGE/current.json"

if [ -n "${STARK_MODELS_DIR:-}" ] && [ -d "$STARK_MODELS_DIR" ]; then
  mkdir -p "$STAGE/models"
  cp -R "$STARK_MODELS_DIR/." "$STAGE/models/"
fi

mkdir -p "$STAGE/licenses"
for license in POCKET_TTS_LICENSE PARAKEET_LICENSE THIRD_PARTY_VOICE.md; do
  if [ -f "$ROOT/backend-rs/crates/stark-voice/$license" ]; then
    cp "$ROOT/backend-rs/crates/stark-voice/$license" "$STAGE/licenses/$license"
  fi
done

"$APP/stark-rune" --version > "$APP/VERSION.txt"
cat > "$STAGE/README.txt" <<EOF
Stark Rune $VERSION ($ARCH)

Install or run from this directory:
  ./install.sh              per-user install under ~/.local
  ./stark-rune              run in place

Speech models are not bundled. Install Parakeet + Silero once:
  ./install-voice.sh

Data lives in \$XDG_DATA_HOME/StarkRune/data
(~/.local/share/StarkRune/data by default).
EOF

# The installer ships inside the tree; rewrite the absolute Exec path at
# install time. Keeping it here makes the tarball self-contained.
cat > "$STAGE/install.sh" <<'INSTALL'
#!/usr/bin/env bash
set -euo pipefail
PREFIX="${PREFIX:-$HOME/.local}"
HERE="$(cd "$(dirname "$0")" && pwd)"
DEST="${STARK_INSTALL_DIR:-$PREFIX/lib/stark-rune}"
BIN="$PREFIX/bin"
ICONS="$PREFIX/share/icons/hicolor/512x512/apps"
APPS="$PREFIX/share/applications"

mkdir -p "$DEST" "$BIN" "$ICONS" "$APPS"
rm -rf "$DEST"
mkdir -p "$DEST"
cp -R "$HERE"/. "$DEST"/
ln -sfn "$DEST/stark-rune" "$BIN/stark-rune"
install -m 644 "$DEST/stark.png" "$ICONS/stark.png"
sed "s|@EXEC@|$DEST/stark-rune|g" "$DEST/stark.desktop" \
  > "$APPS/stark.desktop"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$APPS" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$PREFIX/share/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "Installed Stark to $DEST"
echo "Run: $BIN/stark-rune"
if [ ! -d "$DEST/models/stt" ]; then
  echo "Speech models are missing. Run: $DEST/install-voice.sh"
fi
INSTALL
chmod +x "$STAGE/install.sh"

(cd "$DIST" && tar -czf "StarkRune-$VERSION-$ARCH.tar.gz" "StarkRune-$VERSION-$ARCH")
(cd "$DIST" && sha256sum "StarkRune-$VERSION-$ARCH.tar.gz" > "StarkRune-$VERSION-$ARCH.tar.gz.sha256")

echo "--- package ---"
ls -lh "$DIST/StarkRune-$VERSION-$ARCH.tar.gz" "$DIST/StarkRune-$VERSION-$ARCH.tar.gz.sha256"
echo "--- tree ---"
find "$STAGE" -maxdepth 3 -type f | sort
echo "PACKAGE_OK"
