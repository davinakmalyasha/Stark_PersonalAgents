#!/usr/bin/env bash
# Stark Rune release package (Windows).
#
# Produces:
#   dist/StarkRune-<version>-windows-x86_64/          per-user install tree (flat)
#   dist/StarkRune-<version>-windows-x86_64.zip      manual/offline install
#   dist/StarkRune-<version>-x64.tar.zst              updater payload (whole tree)
#   dist/StarkRune-<version>-x64.tar.zst.sha256
#   dist/StarkRune-Setup-<version>.exe               NSIS bootstrap when makensis exists
#
# The install root is flat and replaced wholesale by the shared `rune-update`
# supervisor on update (StarkRune.exe launcher + stark-rune.exe UI +
# stark-server.exe backend + install.json receipt written/backfilled by the
# installer and first run). Updates are silent and roll back on failure.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DESKTOP="$ROOT/desktop-rune"
VERSION="$(grep '^version' "$DESKTOP/Cargo.toml" | head -1 | cut -d'"' -f2)"
ARCH="windows-x86_64"
DIST="$DESKTOP/dist"
STAGE="$DIST/StarkRune-$VERSION-$ARCH"
PAYLOAD="$DIST/StarkRune-$VERSION-x64.tar.zst"
ROOT_ZIP="$DIST/StarkRune-$VERSION-$ARCH.zip"
TARGET_DIR="${CARGO_TARGET_DIR:-$DESKTOP/target}"
CHANNEL="${STARK_RUNE_BUILD_CHANNEL:-dev}"

if [ "${1:-}" != "--stage-only" ]; then
  STARK_RUNE_BUILD_CHANNEL="$CHANNEL" STARK_RUNE_VERSION="$VERSION" \
  cargo build --manifest-path "$DESKTOP/Cargo.toml" \
    -p stark-rune-app -p stark-launcher \
    --features stark-rune-app/rune-real --release
  cargo build --manifest-path "$ROOT/backend-rs/Cargo.toml" -p stark-server \
    --features voice-stt,voice-stt-vulkan --release
fi

SERVER_BIN="${STARK_SERVER_BIN:-}"
if [ -z "$SERVER_BIN" ]; then
  for candidate in \
    "$ROOT/backend-rs/target/release/stark-server.exe" \
    "$TARGET_DIR/release/stark-server.exe" \
    "D:/cargo-target/stark-server/release/stark-server.exe" \
    "D:/cargo-target/stark/release/stark-server.exe"; do
    if [ -f "$candidate" ]; then SERVER_BIN="$candidate"; break; fi
  done
fi
[ -n "$SERVER_BIN" ] && [ -f "$SERVER_BIN" ] || {
  echo "stark-server.exe not found; set STARK_SERVER_BIN or build backend-rs" >&2
  exit 1
}

APP_BIN="$TARGET_DIR/release/stark-rune.exe"
LAUNCHER_BIN="$TARGET_DIR/release/stark-launcher.exe"
[ -f "$APP_BIN" ] || { echo "missing $APP_BIN" >&2; exit 1; }
[ -f "$LAUNCHER_BIN" ] || { echo "missing $LAUNCHER_BIN" >&2; exit 1; }

rm -rf "$STAGE" "$PAYLOAD" "$ROOT_ZIP"
mkdir -p "$STAGE"

cp "$LAUNCHER_BIN" "$STAGE/StarkRune.exe"
cp "$APP_BIN" "$STAGE/stark-rune.exe"
cp "$SERVER_BIN" "$STAGE/stark-server.exe"
cp "$DESKTOP/assets/stark.ico" "$STAGE/stark.ico"
cp "$DESKTOP/packaging/set-appid.ps1" "$STAGE/set-appid.ps1"

# Shared runtime data stays outside the install root. Parakeet is a
# GGUF model linked into the server; no ONNX Runtime DLL ships with it.
MODELS="${STARK_MODELS_DIR:-$ROOT/backend-rs/models}"
if [ -d "$MODELS" ]; then
  mkdir -p "$STAGE/models"
  cp -R "$MODELS/." "$STAGE/models/"
fi
mkdir -p "$STAGE/licenses"
for license in POCKET_TTS_LICENSE PARAKEET_LICENSE THIRD_PARTY_VOICE.md; do
  if [ -f "$ROOT/backend-rs/crates/stark-voice/$license" ]; then
    cp "$ROOT/backend-rs/crates/stark-voice/$license" "$STAGE/licenses/$license"
  fi
done
"$STAGE/stark-rune.exe" --version > "$STAGE/VERSION.txt"
cat > "$STAGE/README.txt" <<EOF
Stark Rune $VERSION ($ARCH)
Run StarkRune.exe. The launcher starts the bundled backend; updates download
in the background, install on restart, and roll back on failure.
Data lives in %LOCALAPPDATA%\\StarkRune\\data (override with STARK_HARNESS_ROOT).
EOF

# Updater payload: the whole flat install tree as .tar.zst (upstream's
# `windows-x64-zst` target), staged beside the install root by the supervisor.
if command -v zstd >/dev/null 2>&1; then
  (cd "$STAGE" && tar -I zstd -cf "$PAYLOAD" .)
else
  (cd "$STAGE" && tar --zstd -cf "$PAYLOAD" .)
fi
(cd "$DIST" && sha256sum "$(basename "$PAYLOAD")" > "$(basename "$PAYLOAD").sha256")

# Full tree for first install or repair.
(cd "$DIST" && powershell -NoProfile -Command "Compress-Archive -Path '$(cygpath -w "$STAGE")' -DestinationPath '$(cygpath -w "$ROOT_ZIP")' -Force")
(cd "$DIST" && sha256sum "$(basename "$ROOT_ZIP")" > "$(basename "$ROOT_ZIP").sha256")

if command -v makensis >/dev/null 2>&1; then
  makensis -V2 \
    -DSTAGE="$(cygpath -w "$STAGE")" \
    -DVERSION="$VERSION" \
    -DICON="$(cygpath -w "$DESKTOP/assets/stark.ico")" \
    -DOUTFILE="$(cygpath -w "$DIST/StarkRune-Setup-$VERSION.exe")" \
    "$DESKTOP/packaging/StarkRune.nsi"
else
  echo "makensis not found: skipped StarkRune-Setup-$VERSION.exe" >&2
fi

echo "--- payload ---"
ls -lh "$PAYLOAD" "$PAYLOAD.sha256"
echo "--- install tree ---"
ls -lh "$STAGE/StarkRune.exe" "$STAGE/stark-rune.exe" "$STAGE/stark-server.exe"
echo "--- smoke ---"
"$STAGE/stark-rune.exe" --version
"$STAGE/StarkRune.exe" --version
echo "PACKAGE_OK"
