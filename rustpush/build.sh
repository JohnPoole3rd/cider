#!/usr/bin/env bash
# Build the rustpush sidecar. rustpush's build uses prost/protobuf, so it needs
# the Protocol Buffers compiler (protoc) on PATH.
set -euo pipefail
cd "$(dirname "$0")"

# --- ensure protoc is available -------------------------------------------------
if ! command -v protoc >/dev/null 2>&1; then
  echo "==> protoc not found; attempting to install protobuf-compiler"
  SUDO=""
  [ "$(id -u)" -ne 0 ] && command -v sudo >/dev/null 2>&1 && SUDO="sudo"
  if command -v apt-get >/dev/null 2>&1; then
    $SUDO apt-get update -qq && $SUDO apt-get install -y protobuf-compiler
  elif command -v dnf >/dev/null 2>&1; then
    $SUDO dnf install -y protobuf-compiler
  elif command -v pacman >/dev/null 2>&1; then
    $SUDO pacman -S --noconfirm protobuf
  elif command -v apk >/dev/null 2>&1; then
    $SUDO apk add protobuf
  elif command -v brew >/dev/null 2>&1; then
    brew install protobuf
  else
    echo "    install protoc (Protocol Buffers compiler) manually, then re-run." >&2
    exit 1
  fi
fi

# --- build ----------------------------------------------------------------------
echo "==> cargo build --release"
cargo build --release

BIN="$(pwd)/target/release/rustpush-bridge"
echo
echo "Built: $BIN"
echo
echo "Next: point bridge/config.json at it, e.g."
echo "  \"transport_cmd\": \"$BIN\""
echo "and make sure IMESSAGE_HW_IDENTITY points at your hardware-identity.json"
echo "(via bridge config's transport_env, or the sidecar's default path)."