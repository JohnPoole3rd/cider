#!/usr/bin/env bash
# Build the rustpush sidecar.
#
# rustpush is *vendored* into vendor/rustpush by this script, because upstream:
#   1. never committed the FairPlay cert pairs that activation.rs include_bytes!()s
#      (we generate 10 plausible self-signed pairs — swap in Apple's real
#      FairPlay certs here if you have them), and
#   2. keeps ActivationInfo (which OSConfig::build_activation_info returns) in a
#      private module (we add a one-line re-export so it is nameable).
# rustpush's build also needs the Protocol Buffers compiler (protoc); we install
# it if missing.
set -euo pipefail
cd "$(dirname "$0")"

RUSTPUSH_REPO="https://github.com/OpenBubbles/rustpush.git"
VENDOR="vendor/rustpush"

# --- 1. vendor rustpush (shallow clone + submodules) --------------------------
# rustpush's .gitmodules uses SSH urls for some submodules (git@github.com:...);
# rewrite them to HTTPS for this clone so it works without SSH keys.
export GIT_CONFIG_COUNT=1
export GIT_CONFIG_KEY_0="url.https://github.com/.insteadOf"
export GIT_CONFIG_VALUE_0="git@github.com:"
if [ ! -d "$VENDOR/src" ]; then
  echo "==> vendoring rustpush (shallow clone + submodules)"
  git clone --depth 1 --recurse-submodules "$RUSTPUSH_REPO" "$VENDOR"
  git -C "$VENDOR" rev-parse HEAD > vendor/RUSTPUSH_REV
  echo "    pinned at $(cat vendor/RUSTPUSH_REV)"
else
  echo "==> vendor/rustpush already present; skipping clone"
fi

# --- 2. patch: re-export ActivationInfo ---------------------------------------
# OSConfig::build_activation_info returns ActivationInfo, but upstream keeps it in
# a private `mod activation` with only a private `use`. Make that use public so
# implementors can name it. Idempotent: skips if already public.
if ! grep -q "^pub use activation::ActivationInfo;" "$VENDOR/src/lib.rs"; then
  sed -i.bak 's/^use activation::ActivationInfo;$/pub use activation::ActivationInfo;/' "$VENDOR/src/lib.rs"
  rm -f "$VENDOR/src/lib.rs.bak"
  echo "==> patched vendor/rustpush: re-export ActivationInfo"
fi

# --- 2b. apply resilience patches ----------------------------------------------
# cider's fixes on top of the pinned upstream revs — retry loops around
# flaky Apple endpoints (idmsa delegate tokens, GSA 2FA delivery, IDS/APNs
# registration) and graceful anisette error handling — are encoded as patch
# files so a fresh clone reproduces them. Idempotent: skips patches already
# applied; fails loudly if the vendored rev has drifted.
apply_vendor_patch() {
  local dir="$1" patch="$2"
  if git -C "$dir" apply --check "$(pwd)/$patch" 2>/dev/null; then
    git -C "$dir" apply "$(pwd)/$patch"
    echo "==> applied $patch to $dir"
  elif git -C "$dir" apply --reverse --check "$(pwd)/$patch" 2>/dev/null; then
    echo "==> $patch already applied to $dir"
  else
    echo "error: $patch does not apply to $dir (vendored rev drifted? regenerate with git diff)" >&2
    return 1
  fi
}
apply_vendor_patch "$VENDOR" "patches/rustpush.patch"
apply_vendor_patch "$VENDOR/third_party/apple-private-apis" "patches/apple-private-apis.patch"

# --- 3. FairPlay certificates --------------------------------------------------
# activation.rs signs activation requests with 10 numbered FairPlay key pairs:
#   certs/fairplay/<id>.crt = DER certificate
#   certs/fairplay/<id>.pem = DER private key (PKCS#8)
# Upstream never committed them, so generate plausible self-signed pairs.
# Apple's activation service is lenient about the FairPlay chain for device
# registration; if you have Apple's real FairPlay certs, drop them in instead.
FP="$VENDOR/certs/fairplay"
if [ ! -d "$FP" ]; then
  echo "==> generating FairPlay cert pairs"
  command -v openssl >/dev/null 2>&1 || { echo "openssl is required to generate FairPlay certs" >&2; exit 1; }
  mkdir -p "$FP"
  for id in 4056631661436364584235346952193 4056631661436364584235346952194 \
            4056631661436364584235346952195 4056631661436364584235346952196 \
            4056631661436364584235346952197 4056631661436364584235346952198 \
            4056631661436364584235346952199 4056631661436364584235346952200 \
            4056631661436364584235346952201 4056631661436364584235346952208; do
    openssl req -x509 -newkey rsa:2048 -nodes -days 7300 \
      -keyout "$FP/$id.key" -out "$FP/$id.cert" \
      -subj "/CN=FairPlay Server Authentication/O=Apple Inc./C=US" >/dev/null 2>&1
    # rustpush wants DER: .crt = DER certificate, .pem = DER (PKCS#8) private key.
    openssl x509 -in "$FP/$id.cert" -outform DER -out "$FP/$id.crt"
    openssl pkcs8 -topk8 -nocrypt -in "$FP/$id.key" -outform DER -out "$FP/$id.pem"
    rm -f "$FP/$id.key" "$FP/$id.cert"
  done
  echo "    wrote 10 key pairs to $FP"
fi

# --- 4. ensure protoc is available ---------------------------------------------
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
  elif command -v nix-env >/dev/null 2>&1; then
    $SUDO nix-env -iA nixpkgs.protobuf
  elif command -v brew >/dev/null 2>&1; then
    brew install protobuf
  else
    echo "    install protoc (Protocol Buffers compiler) manually, then re-run." >&2
    exit 1
  fi
fi

# --- 5. build -------------------------------------------------------------------
if [ "${1:-}" = "--check" ]; then
  echo "==> cargo check"
  cargo check --message-format=short
  exit 0
fi

echo "==> cargo build --release"
cargo build --release

BIN="$(pwd)/target/release/cider"
echo
echo "Built: $BIN"
echo
echo "Next:"
echo "  1. fabricate a device identity:  $BIN init --seed mybot --out hardware-identity.json"
echo "  2. sign in + run:                CIDER_AGENT_WEBHOOK_URL=http://localhost:8080/imessage \\"
echo "                                     CIDER_HW_IDENTITY=hardware-identity.json $BIN run"