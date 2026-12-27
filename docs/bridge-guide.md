# cider — the Linux-native iMessage bridge

This folder holds **the whole bridge**: one Rust program, `cider`, that wraps
[rustpush](https://github.com/OpenBubbles/rustpush). rustpush registers your Linux process as an
Apple device and speaks iMessage directly (APNs + IDS) — no macOS, no VM. It's the "lightest"
route in [`docs/findings.md`](../docs/findings.md) (option D).

The binary has two commands:

- `cider init` — fabricate a hardware identity JSON and exit (no sign-in).
- `cider run` *(default)* — sign into the bot's Apple identity (a spare address/number on your
  existing Apple account, or a dedicated Apple ID — see
  [`setup-guide.md`](setup-guide.md#0-prerequisites-linux-host)), register the device,
  stream inbound group/DM messages, filter them, POST each to your **agent webhook**, and send the
  agent's reply back over iMessage.

## The program

```
cider/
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
./build.sh                           # -> target/release/cider

# sign in + run (the FIRST run prompts at the TTY for Apple ID + password + 2FA;
# the device identity is fabricated automatically and persisted in the state dir)
CIDER_AGENT_WEBHOOK_URL=http://localhost:8080/imessage \
./target/release/cider run
```

The **first run is interactive** — it reads the Apple ID, password, and (if asked) the 2FA code
from `/dev/tty` (never env/argv). It persists tokens + IDS identity under `CIDER_STATE_DIR`,
so later runs re-register automatically.

### Settings

Settings live in `config.yaml` (copy [`config.example.yaml`](../config.example.yaml) for a
commented template); env vars override the file. Key knobs, all with working defaults:

| Env | Default | What |
|---|---|---|
| `CIDER_AGENT_WEBHOOK_URL` | *(empty)* | where to POST each inbound message (the agent) |
| `CIDER_AGENT_PROVIDER` | `generic` | wire format: `generic` or `openai` |
| `CIDER_DEVICE_NAME` | `cider` | the device name Apple shows |
| `CIDER_STATE_DIR` | `~/.local/share/cider` | where tokens / IDS identity / activation / anisette ADI persist (incl. the fabricated hardware identity) |
| `CIDER_AGENT_TIMEOUT_S` | `60` | how long to wait for the agent to reply |
| `CIDER_WAKE_WORDS` | `cider` | comma-separated wake phrases (group chats) |
| `CIDER_HISTORY_CONTEXT` | `false` | attach recent messages to each webhook call |
| `CIDER_CHAT_FILTER` | *(empty = all)* | comma-separated chat ids to limit the bridge |
| `CIDER_GROUP_ONLY` | `true` | only reply inside group chats |
| `CIDER_RECONNECT_DELAY_S` | `5` | seconds to wait before retrying a failed sign-in |

Full list: [`setup-guide.md`](setup-guide.md#configuration).

> **Build note:** `build.sh` vendors rustpush (clone + submodules), generates the FairPlay cert
> pairs, patches the `ActivationInfo` re-export, and ensures `protoc` is installed before running
> `cargo build --release`. rustpush has no stable API — the pinned revision is recorded in
> `vendor/RUSTPUSH_REV`; re-check the sign-in/pump call sites in `src/transport.rs` when you bump
> it.

## Hardware identity

rustpush presents your process as an Apple device, so it needs a plausible, self-consistent
identity (serial, MLB, UDID, MAC, model). **It's fabricated automatically**: the first `cider run`
generates one and persists it in the state dir
(`~/.local/share/cider/hardware-identity.json`), reusing it across sign-ins. No Mac required.

Optional — `cider init` fabricates one up front if you want a specific model or a reproducible
seed (it writes to the same state-dir location unless `--out` says otherwise):

```bash
./target/release/cider init --seed myproject --model MacBookPro16,1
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

1. The device identity is fabricated automatically on first run and persisted in the state dir
   (see *Hardware identity* above).
2. Anisette data (device-fingerprint headers) is minted **in-process** by cider's built-in
   ClearADI provisioner — pure local crypto: a one-time provisioning exchange against Apple's
   GSA, then per-request OTP generation with no network. No third-party server; the machine
   identity persists under `CIDER_STATE_DIR`.
3. `cider run` signs in **once** with the bot's Apple identity (password + 2FA at the TTY)
   → GSA login → device activation → IDS registration. It re-registers itself afterward —
   and restarts skip sign-in entirely while the persisted session's token is fresh
   (30-min grace), so the daemon comes back without re-typing credentials.
4. Prereq: **Contact Key Verification off** on the bot's Apple ID (opt-in, off by default — usually nothing to do).

Downstream crypto (FairPlay keys, NAC validation) is bundled/derived by rustpush — you only
supply the identity. See [`docs/findings.md`](../docs/findings.md) for the full comparison and
sign-in flow.