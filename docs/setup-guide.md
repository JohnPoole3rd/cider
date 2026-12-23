# Setup guide

End-to-end: hardware identity → rustpush sidecar → sign-in → group chat → bridge → agent.

## 0. Prerequisites (Linux host)

- Rust toolchain (rustpush needs **Rust 1.95+**) + the Protocol Buffers compiler (`protoc`).
- Python 3.9+ for the bridge (stdlib only — no pip packages).
- A **dedicated Apple ID** for the bot (eligible for iMessage, with access to its 2FA).
- An **SMS-capable phone number** to activate iMessage on that Apple ID (cheap prepaid SIM or
  SMS-capable VoIP). The email can be added as a send/receive address *after* activation.

```bash
# sanity checks
cargo --version      # Rust 1.95+
protoc --version     # protobuf compiler
python3 --version
```

## 1. Fabricate a hardware identity

rustpush presents your Linux process as an Apple device, so it needs a plausible, self-consistent
identity (serial, MLB, UDID, MAC, model). Generate one from public format conventions:

```bash
python3 scripts/generate_hw_ids.py --seed mybot --format json \
  --out rustpush/hardware-identity.json
```

See [`rustpush/README.md`](../rustpush/README.md) for the field → `OSConfig` mapping. **Keep this
set stable** — reuse it across sign-ins; don't regenerate between them.

## 2. Build & run the rustpush sidecar

The sidecar is a ready-made Rust program that lives in [`rustpush/`](../rustpush/) — one Cargo
binary (`rustpush-bridge`) that wraps rustpush and exposes a simple **JSON-lines-over-stdio**
contract the bridge can drive. It:

- registers your hardware identity + an Apple ID with Apple's IDS layer,
- streams inbound messages (group chats + DMs),
- sends replies.

Build it with `./rustpush/build.sh` (installs `protoc` if needed, then `cargo build --release`).

**Sidecar contract** (one JSON object per line, both directions):

```
→ request   {"id": 1, "method": "initialize"}
← response  {"id": 1, "result": {...}}
← notify    {"method": "message", "params": {"message": {...}}}
```

Methods the sidecar must support:
- `initialize` — readiness probe.
- `watch.subscribe` (params `{}`) — start streaming; the sidecar emits
  `{"method":"message","params":{"message":{chat_id, chat_name, is_group,
  participants, sender, text, is_from_me, guid}}}` notifications.
- `send` (params `{chat_id, text}`) — deliver a reply.

Optional: `status`, `chats.list` (discovery), and a `watch.overflow` notification
(params `resume_after_rowid`) if you buffer.

> The contract is implemented in `rustpush/src/protocol.rs` + `transport.rs`. If you'd rather
> adapt an existing rustpush-based bridge (e.g.
> [Rustpush-Matrix](https://github.com/jasonlaguidice/imessage) or the
> [Hermes rustpush iMessage plugin](https://github.com/boobutler/hermes-rustpush-imessage)),
> put a thin shim in front of it that matches the contract above.

Set the anisette endpoint via env if you don't want the default remote server:
`IMESSAGE_ANISETTE_URL=https://your-anisette.example.com` (the bridge passes `transport_env`
through to the sidecar).

## 3. Sign in (once)

Sign the sidecar into the **dedicated Apple ID** — like first-time Messages setup on a new Mac:
Apple ID + password + 2FA (typed at the TTY, never in env/argv) → GSA login → device activation
→ IDS registration. The sidecar persists tokens and re-registers itself afterward.

> Prereq: **Contact Key Verification disabled** on the bot's Apple ID. Expect a "new device
> signed in" notification — normal.

## 4. Create the 20-person group chat

Start an iMessage conversation and add the bot's Apple ID/number + your ~19 people.
(All-Apple group = up to 32; mixed with Android = 20.) Note the group's **`chat_id`** —
you'll put it in the bridge config (or leave the filter empty to bridge *all* chats).

## 5. Configure & run the bridge

```bash
cd bridge
cp config.example.json config.json
# edit config.json:
#   transport_cmd        → your sidecar command, e.g. "rustpush-bridge" (or a path)
#   transport_env        → extra env for the sidecar (e.g. IMESSAGE_ANISETTE_URL)
#   agent_webhook_url    → where to POST each inbound message
#   chat_filter          → [] for all chats, or [42] for just your group
#   group_only           → true to only reply in group chats
```

Run it (foreground to start):

```bash
python3 bridge.py
```

You should see it `initialize`, subscribe, and start forwarding. Send a test message to the
group from another phone — the bridge should POST it to your agent webhook and send the reply
back.

### Run as a service (systemd)

```ini
# /etc/systemd/system/imessage-bridge.service
[Unit]
Description=iMessage bridge (rustpush -> AI agent)
After=network-online.target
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

> Ready-made adapters for **OpenCode** and **Hermes Agent** live in `bridge/agents/` — run one
> and point the webhook at it. Full contract: [`docs/agent-integration.md`](agent-integration.md).

> **Claude specifically:** point the webhook at a small service that calls the Claude API
> (or an MCP bridge). The contract is just: inbound JSON in, `{"text": "..."}` out.

## Troubleshooting

| Symptom | Fix |
|---|---|
| iMessage won't activate | Ensure an SMS-capable number is attached to the Apple ID; retry. Contact Key Verification must be off. |
| Sidecar won't sign in | Check the hardware identity is stable + anisette endpoint is reachable (`IMESSAGE_ANISETTE_URL`). |
| Bridge can't start sidecar | Verify `transport_cmd` resolves (on PATH / correct path); check `transport_env`. |
| No inbound messages | Confirm the sidecar emits `watch.subscribe` notifications in the documented shape. |
| Replies duplicate | Don't auto-retry uncertain sends; the bridge logs these. |
| Group has an Android user | Limit is **20** (not 32). Keep the group ≤20 or all-Apple. |
| Apple changes the protocol | rustpush is private-protocol; watch upstream for updates. The dedicated Apple ID keeps this low-stakes. |

## Costs

- **$0/mo** for the bridge + sidecar (self-hosted, stdlib Python, no SaaS).
- Optional: a dedicated phone number for the bot's Apple ID (prepaid/VoIP, a few $/mo).
- Optional: self-hosting an anisette server (if you don't want the default remote one).
