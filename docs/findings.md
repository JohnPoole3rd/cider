# Findings — how to get iMessage on Linux, locally, for a 20‑person group chat

*Researched December 2026. All prices/limits checked against current provider pages.*

## The constraint that decides everything

**Apple has no public server‑side iMessage API.** There is no way for a plain Linux process
to "log into iMessage." Every bridge you'll find is one of three shapes:

1. **Hosted / managed API** — a provider runs the Apple side; you get an API key + number.
2. **Self‑hosted on macOS** — software drives the real Messages.app on a Mac (physical,
   cloud, or **VM**).
3. **Apple Messages for Business** — brand/support channel; the *customer* must start.

Given the requirements — **Linux‑only, runs locally, 20‑person group, own Apple ID** — the
winner is **#2 with a macOS VM on the Linux host**. Reasoning below.

## Options considered

### A) Hosted / managed iMessage API (no Mac anywhere)
Providers: Sendblue, Blooio, LoopMessage, Photon, Claw Messenger, ZeroSettle, Miss Blue, Tuco.

- **Pros:** zero Mac/VM maintenance; agent connects via REST/webhook/MCP; some support group
  chats (Claw Messenger "Growth+" tier; group needs ≥2 registered contacts).
- **Cons:** cloud‑dependent (not "local"); monthly fees (~$5–$289/line); "own Apple ID" is
  usually *their* number/account, not yours; new‑contact limits.
- **Group chat:** yes on higher tiers, but you don't control the Apple identity.
- **Verdict:** great if you want zero ops, but fails the "local + own Apple ID" intent.

### B) Self‑hosted on macOS ← **chosen** (via VM to stay Linux‑host + local)
Tools: **imsg** (OpenClaw), **BlueBubbles**, **pi‑imessage**, AppleScript.

- **imsg** — Swift CLI for Messages.app. `imsg watch --json` streams NDJSON; `imsg rpc` is a
  JSON‑RPC‑2.0 server over stdio built *specifically* for agents/gateways (chats.list,
  watch.subscribe, send, typing…). Group‑aware (`is_group`, `participants`, `--chat-id`).
  macOS 14+. **Linux build is read‑only** (reads a copied `chat.db`; cannot send) — so send/
  receive needs macOS, which the VM provides.
- **BlueBubbles** — Mac server with REST + webhooks; richer (typing, reactions) but more
  setup (server, API password, webhook config). Also runs in Docker per its docs.
- **Verdict:** imsg is the **simplest agent‑native** choice; BlueBubbles is the fallback if
  you want push webhooks instead of a streaming client.

### C) Apple Messages for Business
- Only for verified brands; **customer must initiate**; no agent‑initiated group chats.
- **Verdict:** wrong fit for a personal/group assistant.

### D) Pure‑Linux protocol library — **rustpush** (lightest, no VM)
**[OpenBubbles/rustpush](https://github.com/OpenBubbles/rustpush)** is a Rust library implementing
Apple's private protocols (APNs, IDS, iMessage, FaceTime, FindMy, CloudKit). It registers your
software *as an Apple device*, so it sends/receives iMessage **natively on Linux — no Mac, no VM,
no macOS**. Supports direct + group chats, tapbacks, replies, mentions, edits, attachments,
voice messages, typing indicators, read receipts.

- **Pros:** one Linux process instead of a 4–8 GB VM; same webhook contract as the VM route;
  the bot's Apple ID is disposable if Apple ever changes the protocol.
- **Cons / risks:** private protocol (Apple can change it anytime); **SSPL v1** license (fine for
  self‑hosting); young project (one‑line README, no docs/releases); **Contact Key Verification
  must be disabled**; sign‑in exchanges anisette data with a third‑party server by default
  (self‑hostable via `IMESSAGE_ANISETTE_URL`).
- **Ecosystem:** [jasonlaguidice/imessage](https://github.com/jasonlaguidice/imessage)
  (Rustpush‑Matrix, mautrix bridgev2, Linux‑ready), [boobutler/hermes-rustpush-imessage](https://github.com/boobutler/hermes-rustpush-imessage)
  (Hermes Agent iMessage plugin), OpenBubbles apps (Android/Windows).

**How rustpush signs into an Apple ID** (the only part that touches Apple hardware):

1. **Hardware identity (one‑time).** Apple wants plausible hardware IDs (serial, MLB, UDID,
   product type). Three ways:
   - **Borrow an Intel Mac ~10 min** → one‑time extraction GUI (`tools/extract-key-app` in
     Rustpush‑Matrix). Mac not needed at runtime afterwards.
   - **iPhone relay** → keep an iPhone (iOS 14–17 + TrollStore) always online; rustpush's
     `RelayConfig` borrows its identity via bridge endpoints.
   - **Fabricate IDs** → Apple doesn't strictly validate these; randomizing plausible data
     generally works (maintainer guidance), with slightly more risk of odd activation behavior.
2. **Anisette data.** Device‑fingerprint headers (`X-Apple-I-MD`, `X-Apple-I-MD-M`) for GSA
   login. On Linux these come from a remote anisette‑v3 server (default SideStore's,
   `https://ani.sidestore.io`; override `IMESSAGE_ANISETTE_URL`; self‑hostable). Your Apple ID,
   password, and 2FA never go to that server.
3. **Interactive sign‑in** (like first‑time Messages setup on a new Mac): Apple ID + password +
   2FA (typed at TTY, never env/argv) → GSA login → IDS + MobileMe delegates → device
   activation at `albert.apple.com` (APNs push certificate) → NAC/Absinthe validation → IDS
   registration with automatic heartbeats. **Sign in once**; the daemon persists tokens and
   re‑registers itself.
4. **Apple ID prerequisites:** Contact Key Verification **disabled**; expect a "new device
   signed in" notification; use the **dedicated** Apple ID, never your personal one.

#### Fabricating the hardware identity from public data (no Mac)

You don't need to extract anything from real hardware — Apple validates *plausibility*, not
authenticity. `scripts/generate_hw_ids.py` fabricates a consistent set from public format
conventions (OpenCore `macserial/FORMAT.md` for serial/MLB, The Apple Wiki for the Mac UDID,
IEEE OUI registry for the MAC, public Mac model lists for model + board ID).

Three rules: **plausible format**, **self-consistent** (serial/MLB year-week match the model's
era), and **stable** — `--seed` a set and reuse it across sign-ins; never regenerate between
them.

```bash
python3 scripts/generate_hw_ids.py --seed myproject --format json \
  --out rustpush/hardware-identity.json
```

Only the identity is yours to supply; FairPlay keys are bundled in rustpush and anisette/NAC
are derived from it. See [`rustpush/README.md`](../rustpush/README.md) for the
identity→`OSConfig` mapping.

### E) Historical note — pure‑Linux via cloud bridges (ruled out)
Beeper Desktop (Linux) and mautrix‑imessage route iMessage through **Beeper's cloud** → not
local. rustpush (above) is the maintained pure‑Linux alternative.

## Why the macOS VM (Docker‑OSX) is the "simple" local path

- **Docker‑OSX** (sickcodes, 53k★): one `docker run`/compose service gives you macOS in
  QEMU/KVM. SSH on `:50922`, VNC on `:8888`. Generates unique serial/MLB/MAC for iMessage.
  Supports macOS up to Tahoe (16). Requirements: x86_64 + KVM, ~20 GB disk, BIOS virtualization.
- **OSX‑KVM** (kholia) is the lower‑level alternative (QEMU scripts + OpenCore) if you'd
  rather not use Docker. Same idea, more manual.
- The VM is **just the transport**; your bridge + agent stay on Linux.

## Group‑chat facts (the 20‑person requirement)

- iMessage group = **up to 32 participants** if everyone is Apple; **drops to 20** if any
  participant is Android (SMS/MMS). 20 people is comfortably within limits **as long as the
  group is all‑iMessage** (or exactly 20 if mixed).
- imsg exposes group routing cleanly:
  - group detection: `chat_identifier`/`guid` contains `;+;`; `is_group: true`.
  - inbound fields: `chat_id`, `chat_identifier`, `chat_guid`, `chat_name`, `participants`, `is_group`.
  - send to a group: `imsg send --chat-id 42 --text "..."` (or `--chat-identifier`/`--chat-guid`).
  - group sends **omit `--service`** (they use the chat's existing service).
- `participants` lists **external** handles only (your bot's own handle is implicit).

## "Its own Apple ID" — the right move, with one caveat

- Create a **dedicated Apple ID** for the bot and sign the VM into it. This protects your
  personal account (one real‑world case: an Apple account got permanently flagged after ~10k
  messages in 12h through a single Mac) and gives the agent its own identity.
- **Caveat:** iMessage activation traditionally needs a **phone number** that can receive an
  SMS (the email can be added as a send/receive address *after* activation). So plan a
  **dedicated phone number** (cheap prepaid SIM or SMS‑capable VoIP) for the bot's Apple ID.
  In a VM you also need a valid **serial/MLB/ROM(MAC)** — Docker‑OSX generates these.

## Recommendation

Two viable local paths, both ending in the same webhook contract:

- **Lightest:** **rustpush on Linux** (no VM) — one daemon, own Apple ID, group‑ready. Best if
  you accept private‑protocol risk and disable Contact Key Verification on the bot's ID.
- **Most proven:** **macOS VM (Docker‑OSX) + imsg + a small Linux bridge daemon** — battle‑tested
  transport, no protocol risk. BlueBubbles is the drop‑in alternative if you prefer push
  webhooks; a hosted API is the drop‑in alternative if you'd trade "local" for "zero ops."

Either way: bridge forwards group messages to an AI agent webhook and sends replies back.
Local, Linux‑hosted, own Apple ID, group‑chat ready, no recurring fees.

## Sources
- imsg docs: https://imsg.sh (send.md, groups.md, watch.md, rpc.md) · github.com/openclaw/imsg
- Docker‑OSX: github.com/sickcodes/Docker-OSX · OSX‑KVM: github.com/kholia/OSX-KVM
- rustpush: github.com/OpenBubbles/rustpush · deepwiki.com/OpenBubbles/rustpush
  (auth + identity, platform abstraction) · Rustpush‑Matrix: github.com/jasonlaguidice/imessage
  · Hermes plugin: github.com/boobutler/hermes-rustpush-imessage
- BlueBubbles: bluebubbles.app · docs.bluebubbles.app
- mautrix‑imessage: github.com/mautrix/imessage · Beeper: beeper.com
- Provider pricing: sendblue.com/pricing, blooio.com/pricing, loopmessage.com/pricing,
  photon.codes/pricing, clawmessenger.com/pricing, zerosettle.io, missblue.dev