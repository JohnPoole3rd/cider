#!/usr/bin/env bash
# Build the rustpush sidecar.
#
# rustpush is *vendored* into vendor/rustpush by this script, because upstream:
#   1. never committed the FairPlay cert pairs that activation.rs include_bytes!()s
#      (we stamp a real Apple-chain identity from certs/fairplay-identity/ into 10
#      numbered slots — see section 3), and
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
apply_vendor_patch "$VENDOR/open-absinthe" "patches/open-absinthe.patch"

# --- 3. FairPlay certificates --------------------------------------------------
# activation.rs signs each activation request with one of 10 numbered FairPlay
# key pairs that it include_bytes!()s at compile time:
#   certs/fairplay/<id>.crt = DER certificate — must be a FULL Apple chain
#                            (leaf + FairPlay CA + Apple Root CA); leaf-only is
#                            refused with SIGNATURE_VERIFICATION_FAILED.
#   certs/fairplay/<id>.pem = matching DER private key (PKCS#8)
# Apple verifies the FairPlay signature (RSA-SHA1 PKCS#1 over the serialized
# ActivationInfoXML) against the chain and requires it to anchor to an
# Apple-trusted CA, so self-signed placeholders fail activation. The canonical
# community-extracted identity lives in certs/fairplay-identity/; we stamp it
# into all 10 slots on every run (force-refresh, rewriting only files whose
# content differs) so edits propagate. Falls back to generated placeholders if
# that directory is absent.
FP="$VENDOR/certs/fairplay"
FP_SRC="certs/fairplay-identity"
FP_IDS="4056631661436364584235346952193 4056631661436364584235346952194 4056631661436364584235346952195 4056631661436364584235346952196 4056631661436364584235346952197 4056631661436364584235346952198 4056631661436364584235346952199 4056631661436364584235346952200 4056631661436364584235346952201 4056631661436364584235346952208"
mkdir -p "$FP"
if [ -f "$FP_SRC/fairplay.crt" ] && [ -f "$FP_SRC/fairplay.pem" ]; then
  echo "==> stamping FairPlay slots from $FP_SRC (real Apple chain)"
  for id in $FP_IDS; do
    cmp -s "$FP_SRC/fairplay.crt" "$FP/$id.crt" || cp "$FP_SRC/fairplay.crt" "$FP/$id.crt"
    cmp -s "$FP_SRC/fairplay.pem" "$FP/$id.pem" || cp "$FP_SRC/fairplay.pem" "$FP/$id.pem"
  done
  echo "    stamped 10 FairPlay slots"
else
  echo "==> $FP_SRC missing; generating placeholder FairPlay pairs"
  echo "    (drop a real Apple-chain identity into $FP_SRC for production activation)" >&2
  command -v openssl >/dev/null 2>&1 || { echo "openssl is required to generate FairPlay certs" >&2; exit 1; }
  for id in $FP_IDS; do
    openssl req -x509 -newkey rsa:2048 -nodes -days 7300 \
      -keyout "$FP/$id.key" -out "$FP/$id.cert" \
      -subj "/CN=FairPlay Server Authentication/O=Apple Inc./C=US" >/dev/null 2>&1
    # rustpush wants DER: .crt = DER certificate, .pem = DER (PKCS#8) private key.
    openssl x509 -in "$FP/$id.cert" -outform DER -out "$FP/$id.crt"
    openssl pkcs8 -topk8 -nocrypt -in "$FP/$id.key" -outform DER -out "$FP/$id.pem"
    rm -f "$FP/$id.key" "$FP/$id.cert"
  done
  echo "    wrote 10 placeholder key pairs to $FP"
fi

# --- 4. ensure build tools are available ----------------------------------------
# The build needs more than protoc:
#   * protoc — cloudkit-proto's prost-build compiles the .proto schemas.
#   * make   — openssl-sys vendors OpenSSL (built with make).
#   * clang  — ring/unicorn compile C, and bindgen (unicorn-engine-sys) needs
#     libclang, which ships with clang.
#   * cmake  — unicorn-engine-sys builds the unicorn C engine with CMake.
#   * pkg-config — unicorn's qemu/configure script probes it; without it
#     configure bails before generating config-host.h, breaking the C build.
# Install whatever is missing via the system package manager.
missing_build_tools() {
  local missing=""
  command -v protoc     >/dev/null 2>&1 || missing="$missing protoc"
  command -v make       >/dev/null 2>&1 || missing="$missing make"
  command -v clang      >/dev/null 2>&1 || missing="$missing clang"
  command -v cmake      >/dev/null 2>&1 || missing="$missing cmake"
  command -v pkg-config >/dev/null 2>&1 || missing="$missing pkg-config"
  echo "$missing"
}
TOOLS="$(missing_build_tools)"
if [ -n "$TOOLS" ]; then
  echo "==> installing build tools (missing:$TOOLS)"
  SUDO=""
  [ "$(id -u)" -ne 0 ] && command -v sudo >/dev/null 2>&1 && SUDO="sudo"
  if command -v apt-get >/dev/null 2>&1; then
    $SUDO apt-get update -qq && $SUDO apt-get install -y build-essential protobuf-compiler clang cmake pkg-config
  elif command -v dnf >/dev/null 2>&1; then
    $SUDO dnf install -y protobuf-compiler make clang cmake pkg-config
  elif command -v pacman >/dev/null 2>&1; then
    $SUDO pacman -S --noconfirm protobuf clang base-devel cmake pkg-config   # base-devel: make, etc.
  elif command -v apk >/dev/null 2>&1; then
    $SUDO apk add protobuf clang build-base cmake pkg-config                 # build-base: make, etc.
  elif command -v nix >/dev/null 2>&1; then
    # NixOS (or nix elsewhere): the flake registry resolves packages with no
    # configured nix-channel, unlike the older `nix-env -iA nixpkgs.*` path.
    # Installs into the active user profile (flattens dependency bins too).
    nix profile install nixpkgs#protobuf nixpkgs#gnumake nixpkgs#clang nixpkgs#cmake nixpkgs#pkg-config
  elif command -v brew >/dev/null 2>&1; then
    brew install protobuf make llvm cmake pkg-config                          # llvm provides libclang
  else
    echo "    no known package manager found; install protoc, make, and clang" >&2
    echo "    (libclang for bindgen) manually, then re-run." >&2
    exit 1
  fi
  # Some managers install outside PATH (notably Nix profiles); verify and point
  # at the nix-shell escape hatch if anything is still missing.
  STILL_MISSING="$(missing_build_tools)"
  if [ -n "$STILL_MISSING" ]; then
    echo "    warning: still missing after install:$STILL_MISSING" >&2
    echo "    on NixOS you can build with:" >&2
    echo "      nix-shell -p protobuf gnumake clang cmake pkg-config --run './build.sh'" >&2
  fi
fi

# bindgen (unicorn-engine-sys) locates libclang via LIBCLANG_PATH. libclang
# may live beside the clang binary (system installs) or in a separate Nix
# store package (NixOS, where the wrapper's lib dir has no libclang); locate
# it either way when the var is unset.
if [ -z "${LIBCLANG_PATH:-}" ] && command -v clang >/dev/null 2>&1; then
  for _d in "$(dirname "$(command -v clang)")/../lib" /usr/lib /usr/lib64 /usr/local/lib; do
    if ls "$_d"/libclang.so* >/dev/null 2>&1; then
      export LIBCLANG_PATH="$(cd "$_d" && pwd)"
      break
    fi
  done
  if [ -z "${LIBCLANG_PATH:-}" ]; then
    _lc="$(find /nix/store -maxdepth 3 -path '*clang*' -name 'libclang.so*' 2>/dev/null | head -1)"
    if [ -n "$_lc" ]; then export LIBCLANG_PATH="$(dirname "$_lc")"; fi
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