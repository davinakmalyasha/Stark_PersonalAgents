#!/usr/bin/env bash
# Install Parakeet Unified English and Silero VAD for a Linux Stark Rune
# install. Downloads are pinned by commit and verified by SHA-256.
#
#   ./install-voice.sh [--models-dir DIR]
#
# The default is the models/ directory beside this script (the launcher
# exports it through STARK_MODELS_DIR). A portable/server install can pass
# --models-dir explicitly.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
MODELS="${STARK_MODELS_DIR:-$HERE/models}"

while [ $# -gt 0 ]; do
  case "$1" in
    --models-dir) MODELS="$2"; shift 2 ;;
    -h|--help)
      echo "usage: $0 [--models-dir DIR]"
      exit 0
      ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

command -v curl >/dev/null 2>&1 || { echo "curl is required" >&2; exit 1; }
command -v sha256sum >/dev/null 2>&1 || { echo "sha256sum is required" >&2; exit 1; }

install_model() {
  local name="$1" sha="$2" url="$3" dir="$4" label="$5"
  local dest="$dir/$name"
  mkdir -p "$dir"
  if [ -f "$dest" ]; then
    if [ "$(sha256sum "$dest" | cut -d' ' -f1)" = "$sha" ]; then
      echo "$label already installed: $dest"
      return
    fi
    echo "Existing $label does not match; downloading again."
  fi
  echo "Downloading $name..."
  local temp="$dest.partial"
  curl -fsSL --retry 3 "$url" -o "$temp"
  local actual
  actual="$(sha256sum "$temp" | cut -d' ' -f1)"
  if [ "$actual" != "$sha" ]; then
    rm -f "$temp"
    echo "$label SHA-256 mismatch: $actual" >&2
    exit 1
  fi
  mv "$temp" "$dest"
  echo "Installed $dest"
}

install_model \
  "parakeet-unified-en-0.6b-Q8_0.gguf" \
  "4b50b6dd862bf6e346929aaf4f5eaacec003bfa3f56462d6c874b41ef2f38795" \
  "https://huggingface.co/handy-computer/parakeet-unified-en-0.6b-gguf/resolve/7e948f21b7bdbac698d3318db9d350f1096f3b6c/parakeet-unified-en-0.6b-Q8_0.gguf" \
  "$MODELS/stt/parakeet-unified-en-0.6b" \
  "Parakeet Unified English"

install_model \
  "silero-vad-v6.2-F32.gguf" \
  "0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6" \
  "https://huggingface.co/handy-computer/silero-vad-v6.2-gguf/resolve/a9b2d61c20ae4ddf3644edb34969e8185a485448/silero-vad-v6.2-F32.gguf" \
  "$MODELS/stt" \
  "Silero VAD v6.2"

echo "Speech models installed under $MODELS"
