#!/usr/bin/env bash
# Install imsg inside the macOS VM over SSH.
set -euo pipefail

SSH_HOST="${SSH_HOST:-localhost}"
SSH_PORT="${SSH_PORT:-50922}"
SSH_USER="${SSH_USER:-user}"
SSH="ssh -p ${SSH_PORT} -o StrictHostKeyChecking=accept-new ${SSH_USER}@${SSH_HOST}"

echo "==> Waiting for VM SSH to be ready..."
until $SSH 'true' 2>/dev/null; do
  sleep 5
  echo "   still booting..."
done

echo "==> Installing imsg (Homebrew)..."
$SSH 'brew install steipete/tap/imsg' || {
  echo "   brew failed; falling back to the signed release binary..."
  $SSH 'set -e
    URL=$(curl -fsSL https://api.github.com/repos/openclaw/imsg/releases/latest \
          | grep browser_download_url \
          | grep -iE "macos|darwin" | head -1 \
          | cut -d "\"" -f 4)
    curl -fsSL "$URL" -o /tmp/imsg.zip
    cd /tmp && unzip -o imsg.zip
    sudo cp /tmp/imsg /usr/local/bin/imsg 2>/dev/null || true
    chmod +x /usr/local/bin/imsg 2>/dev/null || true'
}

echo "==> Verifying..."
$SSH 'imsg --version'

cat <<'EOF'

imsg installed. Now grant permissions in the VM (VNC :8888):
  1. System Settings -> Privacy & Security -> Full Disk Access
       enable your terminal / Messages   (so imsg can read chat.db)
  2. System Settings -> Privacy & Security -> Automation
       allow imsg / Messages to control Messages   (so imsg can send)
  3. Relaunch Messages.app.

Then create your group chat and run the bridge:
  python3 bridge/bridge.py
EOF