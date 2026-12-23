# rustpush-bridge — the Linux-native iMessage bridge

This folder holds **the whole bridge**: one Rust program, `rustpush-bridge`, that wraps
[rustpush](https://github.com/OpenBubbles/rustpush). rustpush registers your Linux process as an
Apple device and speaks iMessage directly (APNs + IDS) — no macOS, no VM. It's the "lightest"
route in [`docs/findings.md`](../docs/findings.md) (option D).

The binary has two commands:

- `rustpush-bridge init` — fabricate a hardware identity JSON and exit (no sign-in).
- `rustpush-bridge run` *(default)* — sign into a **dedicated Apple ID**, register the device,
  stream inbound group/DM messages, filter them, POST each to your **agent webhook**, and send the
  agent's reply back over iMessage.

## The program

```
rustpush/
├── Cargo.toml                  # path deps on the vendored rustpush (+ quinn patch)
├── build.sh                    # vendor rustpush, generate FairPlay certs, build
├── hardware-identity.example.json
└── src/
    ├── main.rs                 # CLI: `init` (fabricate identity) | `run` (the daemon)
    ├── identity.rs             # the fabricated hardware identity + its generator
    ├── config.rs               # runtime settings (env)
    ├── os_config.rs            # the OSConfig impl: "what device am I?"
    ├── transport.rs            # sign-in, registration, inbound pump, send
    └── agent.rs                # the webhook client (POST inbound → agent, reply → iMessage)
```

`build.sh` also creates `vendor/rustpush/` (gitignored): a shallow clone of rustpush +
submodules. It's vendored — not a plain git dep — because upstream never committed the FairPlay
certs that `activation.rs` `include_bytes!()`s (the script generates 10 plausible self-signed
pairs) and keeps `ActivationInfo` in a private module (the script adds a one-line re-export). Swap
in Apple's real FairPlay certs under `vendor/rustpush/certs/fairplay/` if you have them.

### Build & run

```bash
cd rustpush
./build.sh                       # -> target/release/rustpush-bridge

# 1. fabricate a device identity (keep it stable — don't regenerate between sign-ins)
./target/release/rustpush-bridge init --seed mybot --out hardware-identity.json

# 2. sign in + run (the FIRST run prompts at the TTY for Apple ID + password + 2FA)
IMESSAGE_AGENT_WEBHOOK_URL=http://localhost:8080/imessage \
IMESSAGE_HW_IDENTITY=hardware-identity.json \
./target/release/rustpush-bridge run
```

The **first run is interactive** — it reads the Apple ID, password, and (if asked) the 2FA code
from `/dev/tty` (never env/argv). It persists tokens + IDS identity under `IMESSAGE_STATE_DIR`,
so later runs re-register automatically.

### Settings (all env, working defaults)

| Env | Default | What |
|---|---|---|
| `IMESSAGE_AGENT_WEBHOOK_URL` | *(empty)* | where to POST each inbound message (the agent) |
| `IMESSAGE_HW_IDENTITY` | `./hardware-identity.json` | path to the fabricated identity JSON |
| `IMESSAGE_STATE_DIR` | `~/.local/share/rustpush-bridge` | where tokens / IDS identity / activation persist |
| `IMESSAGE_DEVICE_NAME` | `iMessage Bridge` | the device name Apple shows |
| `IMESSAGE_ANISETTE_URL` | `https://ani.sidestore.io` | anisette-v3 endpoint (self-host to avoid a 3rd party) |
| `IMESSAGE_AGENT_TIMEOUT_S` | `60` | how long to wait for the agent to reply |
| `IMESSAGE_AGENT_WEBHOOK_HEADERS` | *(empty)* | JSON object of extra headers (e.g. an auth token) |
| `IMESSAGE_CHAT_FILTER` | *(empty = all)* | comma-separated chat ids to limit the bridge |
| `IMESSAGE_GROUP_ONLY` | `true` | only reply inside group chats |
| `IMESSAGE_SKIP_FROM_ME` | `true` | don't react to the bot's own outgoing messages |
| `IMESSAGE_RECONNECT_DELAY_S` | `5` | seconds to wait before retrying a failed sign-in |

> **Build note:** `build.sh` vendors rustpush (clone + submodules), generates the FairPlay cert
> pairs, patches the `ActivationInfo` re-export, and ensures `protoc` is installed before running
> `cargo build --release`. rustpush has no stable API — the pinned revision is recorded in
> `vendor/RUSTPUSH_REV`; re-check the sign-in/pump call sites in `src/transport.rs` when you bump
> it.

## Hardware identity

rustpush presents your process as an Apple device, so it needs a plausible, self-consistent
identity (serial, MLB, UDID, MAC, model). **You fabricate it from public data** — no Mac required:

```bash
./target/release/rustpush-bridge init --seed myproject --out hardware-identity.json
```

`hardware-identity.example.json` shows the shape. Fields map onto rustpush's `OSConfig` trait
(implemented in `src/os_config.rs`):

| Field | rustpush `OSConfig` / activation |
|---|---|
| `product_type` | `build_activation_info` → `product_type` (e.g. `MacBookPro16,1`) |
| `board_id` | activation / recovery plausibility |
| `serial` | `get_serial_number` |
| `mlb` | logic-board identity for IDS registration |
| `udid` | `get_device_uuid` / `get_udid` |
| `mac` / `mac_rom` | `ROM` field (network identity) |

## Rules

1. **Plausible format** — the generator matches public conventions (OpenCore `macserial`, Apple
   Wiki, IEEE OUI).
2. **Self-consistent** — serial/MLB year-week agree with the model's era.
3. **Stable** — generate once (`--seed`), reuse the same set across sign-ins. Never regenerate
   between them.

## From identity to signed-in bot

1. `rustpush-bridge init` → one consistent identity (above).
2. Anisette data is derived from it by an anisette-v3 server (default SideStore's; self-host via
   `IMESSAGE_ANISETTE_URL`).
3. `rustpush-bridge run` signs in **once** with the dedicated Apple ID (password + 2FA at the TTY)
   → GSA login → device activation → IDS registration. It re-registers itself afterward.
4. Prereq: **Contact Key Verification disabled** on the bot's Apple ID.

Downstream crypto (FairPlay keys, NAC validation) is bundled/derived by rustpush — you only
supply the identity. See [`docs/findings.md`](../docs/findings.md) for the full comparison and
sign-in flow.