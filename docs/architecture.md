# Architecture

## Components

| Component | Runs on | Job |
|---|---|---|
| **rustpush sidecar** | Linux host | Wraps [rustpush](https://github.com/OpenBubbles/rustpush); registers as an Apple device, streams inbound messages, sends replies. Speaks JSON-lines over stdio. |
| **bridge.py** | Linux host | The brain. Spawns the sidecar, forwards inbound to the agent, sends replies back. Group-aware. |
| **AI agent** | anywhere (usually Linux) | Receives each message as a webhook, decides the reply. Claude / GPT / OpenCode / Hermes / any model. |

> No macOS, no VM — rustpush implements Apple's private protocols (APNs, IDS, iMessage) directly,
> so a plain Linux process *is* the Apple device.

## Data flow (one group message)

```
1. Person texts the 20-person group
        ▼
2. Apple's iMessage servers push it to your registered device (APNs + IDS)
        ▼
3. rustpush sidecar receives it and emits a JSON-lines notification:
   { "method": "message", "params": { "message": { chat_id, chat_name, is_group,
     participants, sender, text, is_from_me, ... } } }
        ▼
4. bridge.py reads it from the sidecar's stdout, filters:
       - skip is_from_me (the bot's own echo)
       - skip chats not in the configured allow-list (if set)
       - optionally group_only
        ▼
5. bridge.py POSTs to the agent webhook:
   { chat_id, chat_name, is_group, from, text, participants }
        ▼
6. Agent (Claude/…) generates a reply → returns { "text": "..." }
        ▼
7. bridge.py sends { "method": "send", "params": { chat_id, text } } to the sidecar
   → reply lands in the group
```

## Why a sidecar + stdio contract

rustpush is a Rust *library*, not a daemon — so the bridge spawns a small **sidecar** that wraps
it and exposes a minimal **JSON-lines-over-stdio** contract (request/response + notifications).
This keeps the bridge **stdlib-only** and transport-agnostic:

- `initialize` / `status` — readiness probe.
- `watch.subscribe` — stream inbound messages (with `watch.overflow` resume if you buffer).
- `send` — reply to a chat by `chat_id` (groups included).

You can implement the sidecar yourself with rustpush, or put a thin shim over an existing
rustpush-based bridge (Rustpush-Matrix, the Hermes rustpush plugin). The bridge doesn't care
what's inside — it just speaks the contract.

## Scaling to 20 concurrent people

- **Inbound is a stream, not a queue you manage.** The sidecar emits every new message as it
  arrives; 20 people talking just means more notifications flowing through the same subscription.
- **Outbound is serialized** by the sidecar, so concurrent replies can't interleave/corrupt. If
  the agent is slow, the bridge queues agent calls in a small thread pool without blocking the
  stream.
- **Per-message independence:** each group message is handled on its own; no shared state beyond
  the optional cursor. A burst of 20 messages = 20 independent agent round-trips.
- **No per-message fees / rate caps** (unlike hosted APIs) — the only limits are your machine and
  iMessage/Apple's general anti-spam behavior. Keep replies human-paced to stay safe.

## Failure modes & how the bridge handles them

| Failure | Handling |
|---|---|
| Sidecar crashes / restarts | Bridge reconnects the sidecar child and re-subscribes (retry loop). |
| Sign-in / activation lost | Sidecar re-authenticates; bridge backs off and retries. |
| Agent webhook timeout/error | Log + skip that reply (don't crash the stream); optionally retry. |
| Buffer overflow | Resume from `resume_after_rowid` per the sidecar contract. |
| Send outcome uncertain | Don't auto-retry (would duplicate); log for review. |
| Apple changes the private protocol | Watch rustpush upstream for updates; the dedicated Apple ID keeps this low-stakes. |

## Design choices worth knowing

- **Everything on Linux** (sidecar, bridge, agent) keeps the "Linux-only, local" intent — no
  macOS, no VM, nothing to keep a graphical session alive.
- **stdlib-only bridge** (`bridge.py` uses just `json`, `subprocess`, `urllib`, `threading`) —
  no pip install, easy to run anywhere and to audit.
- **Pluggable transport:** the sidecar contract is minimal, so you can swap implementations
  (custom rustpush program, or a shim over an existing bridge) without touching the bridge.
- **Dedicated Apple ID** isolates the agent's identity from your personal account.
- **Group-first but DM-capable:** the bridge filters by `is_group` but can be told to also
  handle DMs (`group_only: false`).

## Alternatives considered

- **macOS VM + imsg** (the heavier, battle-tested route): same webhook contract, but you run a
  macOS VM as the transport. Documented in [`findings.md`](findings.md).
- **BlueBubbles:** a Mac server with REST + webhooks — richer (typing, reactions) but needs a
  Mac. Swap the bridge's transport for its endpoints.
- **Hosted API** (Sendblue, Blooio, Claw): zero ops, but cloud-dependent and weaker on "own Apple
  ID."
