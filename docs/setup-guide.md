# Setup guide

End‑to‑end: VM → Apple ID → imsg → group chat → bridge → agent.

## 0. Prerequisites (Linux host)

- x86_64 Linux with **KVM** (`grep -e vmx -e svm /proc/cpuinfo`, and `/dev/kvm` exists).
- Docker + compose plugin.
- ~20 GB+ free disk (more is better), BIOS virtualization enabled.
- Python 3.9+ for the bridge (stdlib only — no pip packages).

```bash
# sanity checks
ls -l /dev/kvm                 # should exist
docker --version
python3 --version
```

## 1. Start the macOS VM

```bash
cd imessage-bridge
docker compose -f infra/docker-compose.yml up -d
# Podman (no Docker): ./scripts/run-podman.sh
#   or: podman-compose -f infra/docker-compose.yml up -d
```

This launches **Docker‑OSX** (QEMU/KVM) with macOS. Wait a few minutes for first boot.

- **VNC** (to see the macOS desktop): `localhost:8888`
- **SSH** (for the bridge + imsg): `localhost:50922`

> Prefer no Docker? Use [OSX‑KVM](https://github.com/kholia/OSX-KVM) instead — same idea,
> more manual (QEMU scripts + OpenCore). The rest of this guide is identical.

## 2. Create & sign in with a dedicated Apple ID

1. VNC into `localhost:8888`.
2. Go to <https://account.apple.com> (or System Settings → Sign in) and **create a new Apple
   ID** for the bot (e.g. `yourbot.name@icloud.com`). **Don't** use your personal one.
3. **Plan a phone number for activation.** iMessage activation needs a number that can receive
   an SMS. Options: a cheap prepaid SIM, or an SMS‑capable VoIP number. The email can be added
   as a send/receive address *after* activation.
4. In the VM, open **Messages**, sign in with the new Apple ID, and enable **iMessage**.
   - Activation can take a few minutes / one retry. A VM needs a valid serial/MLB/MAC —
     Docker‑OSX generates these automatically (`GENERATE_UNIQUE=true`).
5. Keep the VM **running and signed in**. Messages.app may be launched on demand by imsg.

## 3. Install imsg inside the VM

From the Linux host:

```bash
./scripts/install-imsg-in-vm.sh
```

That SSHes into the VM and:
- installs imsg (Homebrew or the signed release binary),
- reminds you to grant **Full Disk Access** (read `chat.db`) and **Automation → Messages**
  (send) — do these in the VM's System Settings → Privacy & Security, then reopen Messages.

Verify:

```bash
ssh -p 50922 user@localhost 'imsg --version'
ssh -p 50922 user@localhost 'imsg chats --limit 5 --json'
```

## 4. Create the 20‑person group chat

Either:
- **In Messages (VM):** start a new iMessage conversation, add the bot's Apple ID/number +
  your ~19 people. (All‑Apple group = up to 32; mixed with Android = 20.)

Or **via imsg** (once the bot is reachable):

```bash
ssh -p 50922 user@localhost \
  'imsg chat-create --addresses "+14155551234,+14155551235,..." --name "My Group"'
```

Note the group's **`chat_id`** (from `imsg chats --json` → the row with `is_group: true`).
You'll put it in the bridge config (or leave the filter empty to bridge *all* chats).

## 5. Configure & run the bridge

```bash
cd bridge
cp config.example.json config.json
# edit config.json:
#   ssh_host / ssh_port / ssh_user  → match the VM (defaults: localhost / 50922 / user)
#   agent_webhook_url               → where to POST each inbound message
#   chat_filter                     → [] for all chats, or [42] for just your group
#   group_only                      → true to only reply in group chats
```

Run it (foreground to start):

```bash
python3 bridge.py
```

You should see it `initialize`, list chats, subscribe, and start forwarding. Send a test
message to the group from another phone — the bridge should POST it to your agent webhook and
send the reply back.

### Run as a service (systemd)

```ini
# /etc/systemd/system/imessage-bridge.service
[Unit]
Description=iMessage bridge (Linux -> macOS VM -> AI agent)
After=network-online.target docker.service
Wants=network-online.target

[Service]
Type=simple
User=john
WorkingDirectory=/home/john/imessage-bridge/bridge
ExecStart=/usr/bin/python3 /home/john/imessage-bridge/bridge/bridge.py
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now imessage-bridge
journalctl -u imessage-bridge -f
```

## 6. Wire up the AI agent

The bridge POSTs each inbound message to `agent_webhook_url` and expects a reply. Minimal
agent endpoint (any framework):

```python
# agent_server.py  (Flask example) — replace with Claude / GPT / your model
from flask import Flask, request, jsonify
app = Flask(__name__)

@app.post("/imessage")
def imessage():
    m = request.get_json()
    # m = { chat_id, chat_name, is_group, from, text, participants }
    reply = call_your_model(m["text"], history=recent(m["chat_id"]))
    return jsonify({"text": reply})

app.run(port=8080)
```

Then set `"agent_webhook_url": "http://localhost:8080/imessage"` in `config.json`.

> Ready‑made adapters for **OpenCode** and **Hermes Agent** live in `bridge/agents/` — run one
> and point the webhook at it. Full contract: [`docs/agent-integration.md`](agent-integration.md).

> **Claude specifically:** point the webhook at a small service that calls the Claude API
> (or an MCP bridge). The contract is just: inbound JSON in, `{"text": "..."}` out.

## Troubleshooting

| Symptom | Fix |
|---|---|
| iMessage won't activate in the VM | Needs valid serial/MLB/MAC. Docker‑OSX generates them (`GENERATE_UNIQUE=true`). Retry activation; ensure a SMS‑capable number is attached to the Apple ID. |
| `imsg chats` empty / no messages | Grant **Full Disk Access** to the terminal/Messages in the VM, then relaunch Messages. |
| `imsg send` fails | Grant **Automation → Messages** in the VM. Ensure Messages.app can launch (keep VM running). |
| Bridge can't connect | Check `ssh -p 50922 user@localhost` works; confirm VM is up (`docker ps`). |
| Replies duplicate | Don't auto‑retry uncertain sends (`may_have_completed`). Bridge logs these. |
| Group has an Android user | Limit is **20** (not 32). Keep the group ≤20 or all‑Apple. |
| VM slow | Give it more CPU/RAM in `infra/docker-compose.yml` (`EXTRA='-smp 8'`, memory). |

## Costs

- **$0/mo** for the bridge itself (self‑hosted, stdlib Python, no SaaS).
- Optional: a dedicated phone number for the bot's Apple ID (prepaid/VoIP, a few $/mo).
- Optional: cloud Mac (~$70/mo) if you'd rather not run the VM locally — but that breaks
  "runs locally," so it's not the default here.