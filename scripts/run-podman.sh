#!/usr/bin/env bash
# Run the macOS VM with Podman (no Docker, no compose).
# Lean config: macOS Sonoma (14), 8 GB RAM, 4 vCPU.
set -euo pipefail

PODMAN="${PODMAN:-podman}"

command -v "$PODMAN" >/dev/null 2>&1 || {
  echo "ERROR: podman not found. Install it (e.g. sudo apt/dnf install podman)." >&2
  exit 1
}

# Rootless Podman needs /dev/kvm access. Add yourself to the kvm group, then re-login.
if [ ! -r /dev/kvm ]; then
  echo "NOTE: /dev/kvm is not readable."
  echo "      For rootless Podman run:  sudo usermod -aG kvm \$USER  &&  newgrp kvm"
  echo
fi

"$PODMAN" run -d \
  --name imessage-macos \
  --device /dev/kvm \
  -p 50922:10022 \
  -p 8888:8888 \
  -e SHORTNAME=sonoma \
  -e GENERATE_UNIQUE=true \
  -e CPU=Haswell-noTSX \
  -e CPUID_FLAGS="kvm=on,vendor=GenuineIntel,+invtsc,vmware-cpuid-freq=on" \
  -e MASTER_PLIST_URL="https://raw.githubusercontent.com/sickcodes/osx-serial-generator/master/config-custom-sonoma.plist" \
  -e EXTRA="-m 8192 -smp 4" \
  -v imessage_macos_disk:/image \
  -v /tmp/.X11-unix:/tmp/.X11-unix:z \
  sickcodes/docker-osx:latest

echo
echo "VM starting with Podman."
echo "  VNC : localhost:8888   -> dedicated Apple ID + enable iMessage"
echo "  SSH : localhost:50922  -> bridge.py + imsg"
echo
echo "Manage it like any container:"
echo "  $PODMAN logs -f imessage-macos"
echo "  $PODMAN stop  imessage-macos"
echo "  $PODMAN start imessage-macos"