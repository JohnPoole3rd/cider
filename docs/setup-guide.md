# Setup guide

End-to-end: build → hardware identity → sign-in → group chat → webhook → agent.

## 0. Prerequisites (Linux host)

- Rust toolchain (rustpush needs **Rust 1.95+**) + the Protocol Buffers compiler (`protoc`).
- An iMessage-capable identity for the bot. You have two easy options:

  **Option A — add an address or number to your existing Apple account** *(easiest)*.
  If you already have an Apple account, add a spare email address (a `+` alias works, e.g.
  `you+imessagebot@gmail.com`) or a second phone number to it — under Messages → Settings →
  *Send & Receive*, or at appleid.apple.com — with iMessage enabled for it. Then sign cider in
  with your account and pick that address/number as the bot's identity when prompted. Finally,
  **switch that address off on your own devices** (uncheck it under *Send & Receive*) so group
  messages to the bot don't also land on your phone/Mac — no double messages.

  **Option B — create a brand-new Apple ID just for the bot.** The cleanest separation: the bot
  is its own identity and nothing is shared with your personal account. The catch: a fresh Apple
  ID may not have iMessage enabled yet, and getting iMessage activated on one *without an Apple
  device* can be tricky — Apple's activation flow wants an SMS-capable phone number attached and
  tends to assume an iPhone/iPad/Mac is present. Budget some patience (or a cheap prepaid/VoIP
  number) if you go this route.

  Whichever you pick: the bot's address must be able to receive mail/SMS (for activation and 2FA),
  you need access to its 2FA codes, and it can't already be the login of another Apple ID.

> **Will the bot get banned?** Not by the email/number you pick — those don't trigger bans. Bans come
> from *behavior*: spamming, mass-adding people, or getting reported. For a ~20-person group where the
> bot replies at a sane rate, risk is low. Two things to keep in mind: (1) the bot's login address
> **must be unique** (if your Gmail is your personal Apple ID, use a fresh one or a `+` alias);
> (2) the only trade-off of reusing your personal number is *blast radius* — if the bot were ever
> flagged, the taint could stick to your number's reputation. Rate-limit replies and let the group
> know it's a bot, and you're fine.

```bash
# sanity checks
cargo --version      # Rust 1.95+
protoc --version     # protobuf compiler
```

## 1. Build

```bash
./build.sh           # vendors rustpush, generates FairPlay certs, cargo build --release
```

Produces `target/release/cider` — the whole bridge in one binary. (Add
`--check` to `build.sh` for a fast type-check instead of a full build.)

## 2. Device identity (automatic)

rustpush presents your Linux process as an Apple device, so it needs a plausible, self-consistent
identity (serial, MLB, UDID, MAC, model). **You don't need to do anything**: the first `cider run`
fabricates one and persists it in the state dir (`~/.local/share/cider/hardware-identity.json`),
then reuses it across sign-ins — regenerating it would make Apple see a "new device" every time.

Optional — if you want a specific model or a reproducible identity, `cider init` writes one for
you (to the same state-dir location unless you point it elsewhere):

```bash
./target/release/cider init --seed mybot --model MacBookPro16,1
./target/release/cider init --list-models   # see the model table
```

See [`bridge-guide.md`](bridge-guide.md) for the field → `OSConfig` mapping.

## 3. Sign in + run

```bash
CIDER_AGENT_WEBHOOK_URL=http://localhost:8080/imessage \
./target/release/cider run
```

`run` (the default — you can also omit it) signs the bot into its Apple identity like
first-time Messages setup on a new Mac: Apple ID + password + 2FA (typed at the TTY, never in
env/argv) → GSA login → device activation → IDS registration. It persists tokens and re-registers
itself on later runs, so **only the first run is interactive**. On first sign-in you pick which
address the bot presents (the spare one you added, or the new Apple ID).

> Prereq: **Contact Key Verification off** on the bot's Apple ID — it's opt-in and off by default,
> so usually there's nothing to do (just confirm). Expect a "new device signed in" notification — normal.

Send a test message to the group from another phone — the bridge should POST it to your agent
webhook and send the reply back.

### Configuration

Settings live in `config.yaml` (path via `CIDER_CONFIG`, default `./config.yaml`) — copy
[`config.example.yaml`](../config.example.yaml) as a commented template. Every key is optional
(omit = built-in default), and env vars override the file, so you can keep secrets out of it:

| Env | Default | What |
|---|---|---|
| `CIDER_AGENT_WEBHOOK_URL` | *(empty)* | where to POST each inbound message (the agent) |
| `CIDER_AGENT_PROVIDER` | `generic` | wire format: `generic` or `openai` (OpenAI-compatible server) |
| `CIDER_AGENT_MODEL` | *(empty)* | model name (openai provider only) |
| `CIDER_AGENT_EXTRA_CONTEXT` | *(empty)* | standing instructions sent on every call |
| `CIDER_AGENT_TIMEOUT_S` | `60` | how long to wait for the agent to reply |
| `CIDER_AGENT_WEBHOOK_HEADERS` | *(empty)* | JSON object of extra headers (e.g. an auth token) |
| `CIDER_DEVICE_NAME` | `cider` | the device name Apple shows |
| `CIDER_STATE_DIR` | `~/.local/share/cider` | tokens / IDS identity / activation / anisette ADI persist here (incl. the fabricated hardware identity) |
| `CIDER_CHAT_FILTER` | *(empty = all)* | comma-separated chat ids to limit the bridge |
| `CIDER_GROUP_ONLY` | `true` | only reply inside group chats |
| `CIDER_WAKE_WORDS` | `cider` | comma-separated wake phrases (group chats) |
| `CIDER_ENGAGEMENT_WINDOW_S` | `300` | conversation-window length after each engage |
| `CIDER_HISTORY_CONTEXT` | `false` | attach the chat's recent messages to each webhook call |
| `CIDER_HISTORY_LOOKBACK_S` | `3600` | how far back the history window reaches |
| `CIDER_HISTORY_MAX_MESSAGES` | `50` | cap on history entries kept |
| `CIDER_VCARD_ENABLED` | `true` | share the bot's contact card when asked |
| `CIDER_VCARD_NAME` | `Cider` | name on the contact card |
| `CIDER_VCARD_PHOTO` | *(empty)* | photo file embedded in the card |
| `CIDER_OWNER_ADDRESSES` | *(empty)* | extra owner addresses (account addresses are automatic) |
| `CIDER_ALLOWED_SENDERS` | *(empty = owners only)* | senders allowed to trigger the agent |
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
| Bridge won't sign in | Check the hardware identity is stable. Transient refusals (`-28248` SMS throttle, 5xx, `-29004` environment mismatch) auto-retry with the same persisted in-process anisette identity (no re-provisioning); a *persistent* `-29004` means the claimed client environment and the ADI disagree — keep `X-MMe-Client-Info` unified on one identity. |
| Messages received but no reply | Set `CIDER_AGENT_WEBHOOK_URL`; check the agent is up and returns `{"text": ...}`. |
| No inbound messages | Confirm the group includes the bot's Apple ID; check `CIDER_GROUP_ONLY` / `CIDER_CHAT_FILTER`. |
| Replies duplicate | Don't auto-retry uncertain sends; the bridge logs these. |
| Group has an Android user | Limit is **20** (not 32). Keep the group ≤20 or all-Apple. |
| Apple changes the protocol | rustpush is private-protocol; watch upstream for updates. The dedicated Apple ID keeps this low-stakes. |

## Costs

- **$0/mo** for the bridge (self-hosted Rust binary, no SaaS).
- Optional: a dedicated phone number for the bot's Apple ID (prepaid/VoIP, a few $/mo).
- Optional: self-hosting an anisette server (if you don't want the default remote one).