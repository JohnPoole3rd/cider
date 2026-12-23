#!/usr/bin/env bash
# Bootstrap the macOS VM for the iMessage bridge.
set -euo pipefail
cd "$(dirname "$0")/.."

echo "==> Checking KVM..."
if [ ! -e /dev/kvm ]; then
  echo "ERROR: /dev/kvm not found. Enable virtualization in your BIOS and"
  echo "       make sure the kvm module is loaded (sudo modprobe kvm)."
  exit 1
fi

echo "==> Starting macOS VM (Docker-OSX)..."
docker compose -f infra/docker-compose.yml up -d

echo "==> Waiting for the VM to boot (first boot can take a few minutes)..."
for i in $(seq 1 36); do
  if ssh -p 50922 -o StrictHostKeyChecking=accept-new -o ConnectTimeout=5 \
       user@localhost 'true' 2>/dev/null; then
    echo "==> VM is up and SSH is reachable."
    break
  fi
  sleep 5
done

cat <<'EOF'

VM running.
  VNC : localhost:8888   -> create/sign in with a DEDICATED Apple ID, enable iMessage
  SSH : localhost:50922  -> bridge.py + imsg connect here

Next:
  ./scripts/install-imsg-in-vm.sh
EOF