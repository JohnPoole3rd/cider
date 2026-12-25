# Setup guide

End-to-end: build → hardware identity → sign-in → group chat → webhook → agent.

## 0. Prerequisites (Linux host)

- Rust toolchain (rustpush needs **Rust 1.95+**) + the Protocol Buffers compiler (`protoc`).
- An Apple ID for the bot (eligible for iMessage, with access to its 2FA). A **dedicated** Apple ID
  is cleanest — it keeps the bot's identity separate from your personal account — but the email and
  phone behind it can be everyday ones.
- An **SMS-capable phone number** to activate iMessage on that Apple ID. Your personal mobile works
  fine (2FA codes land on it); a cheap prepaid SIM or VoIP number is only needed if you want to keep
  the bot's number fully separate. The email can be added as a send/receive address *after*
  activation.

> **Will the bot get banned?** Not by the email/number you pick — those don't trigger bans. Bans come
> from *behavior*: spamming, mass-adding people, or getting reported. For a ~20-person group where the
> bot replies at a sane rate, risk is low. Two things to keep in mind: (1) the bot's Apple ID **email
> must be unique** — it can't already be the login of another Apple ID (if your Gmail is your personal
> Apple ID, use a fresh one or a `+` alias like `you+imessagebot@gmail.com`); (2) the only trade-off of
> reusing your personal number is *blast radius* — if the bot were ever flagged, the taint could stick
> to your number's reputation. Rate-limit replies and let the group know it's a bot, and you're fine.

```bash
# sanity checks
cargo --version      # Rust 1.95+
protoc --version     # protobuf compiler
```

## 1. Build

```bash
cd rustpush
./build.sh           # vendors rustpush, generates FairPlay certs, cargo build --release
```

Produces `target/release/cider` — the whole bridge in one binary. (Add
`--check` to `build.sh` for a fast type-check instead of a full build.)

## 2. Fabricate a hardware identity

rustpush presents your Linux process as an Apple device, so it needs a plausible, self-consistent
identity (serial, MLB, UDID, MAC, model). The `init` command generates one from public format
conventions — no Mac required:

```bash
./target/release/cider init --seed mybot --out hardware-identity.json
./target/release/cider init --list-models   # see the model table
```

See [`bridge-guide.md`](../bridge-guide.md) for the field → `OSConfig` mapping. **Keep this
set stable** — reuse it across sign-ins; don't regenerate between them, or Apple sees a "new
device" every time.

## 3. Sign in + run

```bash
CIDER_AGENT_WEBHOOK_URL=http://localhost:8080/imessage \
CIDER_HW_IDENTITY=hardware-identity.json \
./target/release/cider run
```

`run` (the default — you can also omit it) signs the bot into the **dedicated Apple ID** like
first-time Messages setup on a new Mac: Apple ID + password + 2FA (typed at the TTY, never in
env/argv) → GSA login → device activation → IDS registration. It persists tokens and re-registers
itself on later runs, so **only the first run is interactive**.

> Prereq: **Contact Key Verification off** on the bot's Apple ID — it's opt-in and off by default,
> so usually there's nothing to do (just confirm). Expect a "new device signed in" notification — normal.

Send a test message to the group from another phone — the bridge should POST it to your agent
webhook and send the reply back.

### Configuration (all env)

Every setting has a working default; set what you need:

| Env | Default | What |
|---|---|---|
| `CIDER_AGENT_WEBHOOK_URL` | *(empty)* | where to POST each inbound message (the agent) |
| `CIDER_HW_IDENTITY` | `./hardware-identity.json` | path to the fabricated identity JSON |
| `CIDER_STATE_DIR` | `~/.local/share/cider` | tokens / IDS identity / activation persist here |
| `CIDER_DEVICE_NAME` | `cider` | the device name Apple shows |
| `CIDER_ANISETTE_URL` | pool: `ani.sidestore.io`, `ani3.stikstore.app`, `anisette.crystall1ne.dev`, `ani.jaydenha.uk` | anisette-v3 endpoint(s) — comma-separated list; cider rotates servers on failed sign-ins (self-host to avoid a 3rd party) |
| `CIDER_AGENT_TIMEOUT_S` | `60` | how long to wait for the agent to reply |
| `CIDER_AGENT_WEBHOOK_HEADERS` | *(empty)* | JSON object of extra headers (e.g. an auth token) |
| `CIDER_CHAT_FILTER` | *(empty = all)* | comma-separated chat ids to limit the bridge |
| `CIDER_GROUP_ONLY` | `true` | only reply inside group chats |
| `CIDER_SKIP_FROM_ME` | `true` | don't react to the bot's own outgoing messages |
| `CIDER_RECONNECT_DELAY_S` | `5` | seconds to wait before retrying a failed sign-in |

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
Environment=CIDER_AGENT_WEBHOOK_URL=http://localhost:8080/imessage
Environment=CIDER_HW_IDENTITY=/home/john/imessage-bridge/hardware-identity.json
ExecStart=/home/john/imessage-bridge/target/release/cider run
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

## 4. Create the 20-person group chat

Start an iMessage conversation and add the bot's Apple ID/number + your ~19 people.
(All-Apple group = up to 32; mixed with Android = 20.) To bridge only that group, set
`CIDER_CHAT_FILTER` to its chat id (shown in the logs as messages arrive); leave it empty to
bridge *all* chats.

## 5. Wire up the AI agent

The bridge POSTs each inbound message to `CIDER_AGENT_WEBHOOK_URL` and expects a reply.
Minimal agent endpoint (any framework):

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

Then set `CIDER_AGENT_WEBHOOK_URL=http://localhost:8080/imessage`.

> Ready-made adapters for **OpenCode** and **Hermes Agent** live in `examples/` — run one and
> point the webhook at it. Full contract: [`docs/agent-integration.md`](agent-integration.md).

> **Claude specifically:** point the webhook at a small service that calls the Claude API
> (or an MCP bridge). The contract is just: inbound JSON in, `{"text": "..."}` out.

## Troubleshooting

| Symptom | Fix |
|---|---|
| iMessage won't activate | Ensure an SMS-capable number is attached to the Apple ID; retry. Contact Key Verification should be off (opt-in, off by default). |
| Bridge won't sign in | Check the hardware identity is stable + anisette endpoint(s) reachable (`CIDER_ANISETTE_URL`). Transient refusals (`-28248` SMS throttle, 5xx, `-29004` environment mismatch) auto-retry with a freshly provisioned identity; a *persistent* `-29004` means the claimed client environment and the ADI-minting server disagree — keep `X-MMe-Client-Info` unified on one identity. |
| Messages received but no reply | Set `CIDER_AGENT_WEBHOOK_URL`; check the agent is up and returns `{"text": ...}`. |
| No inbound messages | Confirm the group includes the bot's Apple ID; check `CIDER_GROUP_ONLY` / `CIDER_CHAT_FILTER`. |
| Replies duplicate | Don't auto-retry uncertain sends; the bridge logs these. |
| Group has an Android user | Limit is **20** (not 32). Keep the group ≤20 or all-Apple. |
| Apple changes the protocol | rustpush is private-protocol; watch upstream for updates. The dedicated Apple ID keeps this low-stakes. |

## Costs

- **$0/mo** for the bridge (self-hosted Rust binary, no SaaS).
- Optional: a dedicated phone number for the bot's Apple ID (prepaid/VoIP, a few $/mo).
- Optional: self-hosting an anisette server (if you don't want the default remote one).