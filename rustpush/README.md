# rustpush path — Linux-native iMessage (no VM)

This folder holds the **lightweight transport**: [rustpush](https://github.com/OpenBubbles/rustpush)
registers your Linux process as an Apple device and speaks iMessage directly — no macOS, no VM.
It's the "lightest" route in [`docs/findings.md`](../docs/findings.md) (option D).

The **sidecar** — one elegant Rust program that wraps rustpush and does everything the bridge
needs — lives here too.

## The sidecar program

A single Cargo binary, `rustpush-bridge`, that:

- presents your process to Apple as a specific Mac (via the fabricated hardware identity),
- signs into a **dedicated Apple ID** (interactive on first run),
- registers the device + IDS identity,
- streams inbound group/DM messages and sends replies,
- speaks the **JSON-lines-over-stdio** contract `bridge.py` drives.

```
rustpush/
├── Cargo.toml                  # path deps on the vendored rustpush (+ quinn patch)
├── build.sh                    # vendor rustpush, generate FairPlay certs, build
├── hardware-identity.example.json
└── src/
    ├── main.rs                 # entry: config -> OSConfig -> connect -> serve protocol
    ├── config.rs               # env settings + HardwareIdentity (JSON)
    ├── os_config.rs            # the OSConfig impl: "what device am I?"
    ├── protocol.rs             # JSON-lines wire contract with the bridge
    └── transport.rs            # sign-in, registration, inbound pump, send
```

`build.sh` also creates `vendor/rustpush/` (gitignored): a shallow clone of
rustpush + submodules. It's vendored — not a plain git dep — because upstream
never committed the FairPlay certs that `activation.rs` `include_bytes!()`s
(the script generates 10 plausible self-signed pairs) and keeps `ActivationInfo`
in a private module (the script adds a one-line re-export). Swap in Apple's real
FairPlay certs under `vendor/rustpush/certs/fairplay/` if you have them.

### Build & run

```bash
cd rustpush
./build.sh                       # -> target/release/rustpush-bridge
```

Then point the bridge at it (`bridge/config.json`):

```json
{
  "transport_cmd": "/abs/path/to/rustpush/target/release/rustpush-bridge",
  "transport_env": {
    "IMESSAGE_HW_IDENTITY": "/abs/path/to/hardware-identity.json",
    "IMESSAGE_STATE_DIR": "/abs/path/to/state"
  }
}
```

The **first run is interactive** — it reads the Apple ID, password, and (if asked) the 2FA code
from `/dev/tty` (never stdin, which the bridge owns for the protocol, and never env/argv). It
persists tokens + IDS identity under `IMESSAGE_STATE_DIR`, so later runs re-register automatically.

### Settings (all env, forwarded by the bridge via `transport_env`)

| Env | Default | What |
|---|---|---|
| `IMESSAGE_HW_IDENTITY` | `./hardware-identity.json` | path to the fabricated identity JSON |
| `IMESSAGE_ANISETTE_URL` | `https://ani.sidestore.io` | anisette-v3 endpoint (self-host to avoid a 3rd party) |
| `IMESSAGE_STATE_DIR` | `~/.local/share/rustpush-bridge` | where tokens / IDS identity / activation persist |
| `IMESSAGE_DEVICE_NAME` | `iMessage Bridge` | the device name Apple shows |

> **Build note:** `build.sh` vendors rustpush (clone + submodules), generates the FairPlay
> cert pairs, patches the `ActivationInfo` re-export, and ensures `protoc` is installed before
> running `cargo build --release`. rustpush has no stable API — the pinned revision is recorded
> in `vendor/RUSTPUSH_REV`; re-check the sign-in/pump call sites in `src/transport.rs` when you
> bump it.

## Hardware identity

rustpush presents your process as an Apple device, so it needs a plausible, self-consistent
identity (serial, MLB, UDID, MAC, model). **You fabricate it from public data** — no Mac required:

```bash
python3 ../scripts/generate_hw_ids.py --seed myproject --format json \
  --out hardware-identity.json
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

1. **Plausible format** — the tool matches public conventions (OpenCore `macserial`, Apple Wiki, IEEE OUI).
2. **Self-consistent** — serial/MLB year-week agree with the model's era.
3. **Stable** — generate once (`--seed`), reuse the same set across sign-ins. Never regenerate between them.

## From identity to signed-in bot

1. `generate_hw_ids.py` → one consistent identity (above).
2. Anisette data is derived from it by an anisette-v3 server (default SideStore's; self-host via
   `IMESSAGE_ANISETTE_URL`).
3. The sidecar signs in **once** with the dedicated Apple ID (password + 2FA at the TTY) → GSA
   login → device activation → IDS registration. It re-registers itself afterward.
4. Prereq: **Contact Key Verification disabled** on the bot's Apple ID.

Downstream crypto (FairPlay keys, NAC validation) is bundled/derived by rustpush — you only
supply the identity. See [`docs/findings.md`](../docs/findings.md) for the full comparison and
sign-in flow.