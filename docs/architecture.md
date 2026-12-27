# Architecture

## Components

| Component | Runs on | Job |
|---|---|---|
| **cider** | Linux host | One Rust binary. `init` fabricates a device identity; `run` signs into Apple, registers the device, streams inbound messages, filters them, POSTs to the agent webhook, and sends replies back. Wraps [rustpush](https://github.com/OpenBubbles/rustpush) (APNs / IDS / iMessage). |
| **AI agent** | anywhere (usually Linux) | Receives each message as a webhook, decides the reply. Claude / GPT / OpenCode / Hermes / any model. |

> No macOS, no VM — rustpush implements Apple's private protocols (APNs, IDS, iMessage) directly,
> so a plain Linux process *is* the Apple device. The bridge is a **single binary**: no separate
> daemon, no subprocesses, no second language.

## Data flow (one group message)

```
1. Person texts the 20-person group
        ▼
2. Apple's iMessage servers push it to your registered device (APNs + IDS)
        ▼
3. cider receives + decodes it, assigns a stable chat_id, and filters:
       - skip is_from_me (the bot's own echo)
       - skip chats not in the configured allow-list (if set)
       - optionally group_only
        ▼
4. cider POSTs to the agent webhook:
   { chat_id, chat_name, is_group, from, text, participants }
        ▼
5. Agent (Claude/…) generates a reply → returns { "text": "..." }
        ▼
6. cider sends the reply as an iMessage to the same chat_id
   → reply lands in the group
```

## Why a single binary

rustpush is a Rust *library*, not a daemon — so `cider` wraps it into one self-contained
program. A single process does everything: sign-in, registration, inbound pump, filtering, the
agent webhook, and replies. No subprocesses, no IPC, no second language to run. Configuration
lives in `config.yaml` (see `config.example.yaml`), with env-var overrides and working defaults
for every key.

The module layout mirrors the responsibilities:

- `identity.rs` — the fabricated hardware identity + `generate()` (the `init` command).
- `os_config.rs` — the `OSConfig` impl: "what device am I?" (built from the identity).
- `transport.rs` — sign-in, device registration, inbound pump, `send_reply`.
- `agent.rs` — the webhook client (POST inbound → agent, parse reply).
- `config.rs` — settings: `config.yaml` + env-var overrides, working defaults.
- `main.rs` — the `init` / `run` CLI + the forwarder loop.

## Scaling to 20 concurrent people

- **Inbound is a stream, not a queue you manage.** The pump emits every new message as it arrives;
  20 people talking just means more messages flowing through the same connection.
- **Each message is handled in its own task**, so a slow agent can't block the stream.
- **Per-message independence:** each group message is handled on its own; the only shared state is
  the chat registry (stable `chat_id`s). A burst of 20 messages = 20 independent agent round-trips.
- **No per-message fees / rate caps** (unlike hosted APIs) — the only limits are your machine and
  iMessage/Apple's general anti-spam behavior. Keep replies human-paced to stay safe.

## Failure modes & how the bridge handles them

| Failure | Handling |
|---|---|
| Sign-in / registration fails | The connector retries with backoff (`CIDER_RECONNECT_DELAY_S`); the daemon stays up. |
| Agent webhook timeout/error | Log + skip that reply (don't crash the stream); optionally retry. |
| Send outcome uncertain | Don't auto-retry (would duplicate); log for review. |
| Apple changes the private protocol | Watch rustpush upstream for updates; the bot's separate identity keeps this low-stakes. |

## Design choices worth knowing

- **One Rust binary** (`init` + `run`) — no Python, no subprocess management, easy to run anywhere
  and to audit.
- **Config file + env overrides** — `config.yaml` with sensible defaults; set only what you
  need, or override any key via env (`CIDER_AGENT_WEBHOOK_URL`, filters, state dir, …).
- **Pluggable agent** — the webhook contract is minimal, so any model/framework can be the brain
  without touching the bridge.
- **Separate bot identity** — a spare address/number on your existing Apple account, or a
  dedicated Apple ID; either way the agent's identity stays distinct from your everyday one.
- **Group-first but DM-capable:** the bridge filters by `is_group` but can be told to also
  handle DMs (`CIDER_GROUP_ONLY=false`).

## Alternatives considered

- **macOS VM + imsg** (the heavier, battle-tested route): same webhook contract, but you run a
  macOS VM as the transport. Documented in [`findings.md`](findings.md).
- **BlueBubbles:** a Mac server with REST + webhooks — richer (typing, reactions) but needs a
  Mac. Swap the bridge's transport for its endpoints.
- **Hosted API** (Sendblue, Blooio, Claw): zero ops, but cloud-dependent and weaker on "own Apple
  ID."