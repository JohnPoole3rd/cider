# rustpush path — Linux-native iMessage (no VM)

This folder is the **lightweight transport option**: [rustpush](https://github.com/OpenBubbles/rustpush)
registers your Linux process as an Apple device and speaks iMessage directly — no macOS, no VM.
It's the "lightest" route in [`docs/findings.md`](../docs/findings.md) (option D).

## Hardware identity

rustpush presents your process as an Apple device, so it needs a plausible, self-consistent
hardware identity (serial, MLB, UDID, MAC, model). **You fabricate it from public data** — no
Mac required. Generate one with the repo tool:

```bash
python3 ../scripts/generate_hw_ids.py --seed myproject --format json \
  --out hardware-identity.json
```

`hardware-identity.example.json` shows the shape. Fields map onto rustpush's `OSConfig` trait:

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
3. Sign in **once** with the dedicated Apple ID (password + 2FA at the TTY) → GSA login → device
   activation → IDS registration. The daemon re-registers itself afterward.
4. Prereq: **Contact Key Verification disabled** on the bot's Apple ID.

Downstream crypto (FairPlay keys, NAC validation) is bundled/derived by rustpush — you only
supply the identity. See [`docs/findings.md`](../docs/findings.md) for the full comparison and
sign-in flow.
