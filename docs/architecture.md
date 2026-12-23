# Architecture

## Components

| Component | Runs on | Job |
|---|---|---|
| **macOS VM** (Docker‑OSX) | Linux host | Hosts Messages.app signed into the **dedicated Apple ID**. The iMessage transport. |
| **imsg** | inside the VM | Reads `chat.db`, streams new messages, sends via Messages.app. Exposes `imsg rpc` (JSON‑RPC over stdio). |
| **bridge.py** | Linux host | The brain. SSHes into the VM, runs `imsg rpc`, forwards inbound to the agent, sends replies back. Group‑aware. |
| **AI agent** | anywhere (usually Linux) | Receives each message as a webhook, decides the reply. Claude / GPT / any model. |

## Data flow (one group message)

```
1. Person texts the 20‑person group
        ▼
2. Messages.app (in VM) writes the row to ~/Library/Messages/chat.db
        ▼
3. imsg watch / watch.subscribe detects it (kqueue + poll fallback) and emits JSON:
   { chat_id, chat_name, is_group, participants, sender, text, is_from_me, ... }
        ▼
4. bridge.py (Linux) reads the notification over SSH, filters:
      - skip is_from_me (the bot's own echo)
      - skip chats not in the configured allow‑list (if set)
      - optionally group_only
        ▼
5. bridge.py POSTs to the agent webhook:
   { chat_id, chat_name, is_group, from, text, participants }
        ▼
6. Agent (Claude/…) generates a reply → returns { "text": "..." }
        ▼
7. bridge.py calls imsg rpc send { chat_id, text }  →  reply lands in the group
```

## Why `imsg rpc` (and not raw `watch`)

`imsg rpc` is a **single long‑lived process** speaking JSON‑RPC 2.0 over stdio — no TCP port,
no daemon to install. One SSH connection gives you everything:

- `initialize` / `status` — readiness probe.
- `chats.list` / `chats.get` — discover chats + participants (find your group's `chat_id`).
- `watch.subscribe` — stream inbound messages (with `since_rowid` resume + overflow handling).
- `send` — reply to a chat by `chat_id` (groups included).
- `typing` — optional typing indicator while the model thinks.

The bridge in this repo uses exactly that: one `ssh … imsg rpc` child process, a reader
thread demultiplexing responses vs. `message` notifications, and a worker loop that calls the
agent and sends replies.

## Scaling to 20 concurrent people

- **Inbound is a stream, not a queue you manage.** `watch.subscribe` emits every new row as it
  is written; 20 people talking just means more notifications flowing through the same
  subscription. imsg buffers up to `buffer_limit` (default 256) and tells you to resume with
  `resume_after_rowid` if it ever overflows.
- **Outbound is serialized by imsg** (FIFO mutation lane), so concurrent replies can't
  interleave/corrupt. If the agent is slow, the bridge can queue agent calls in a small thread
  pool without blocking the watch stream.
- **Per‑message independence:** each group message is handled on its own; no shared state
  beyond the optional cursor. A burst of 20 messages = 20 independent agent round‑trips.
- **No per‑message fees / rate caps** (unlike hosted APIs) — the only limits are your machine
  and iMessage/Apple's general anti‑spam behavior. Keep replies human‑paced to stay safe.

## Failure modes & how the bridge handles them

| Failure | Handling |
|---|---|
| VM reboots / SSH drops | Bridge reconnects the `imsg rpc` child and re‑subscribes (retry loop). |
| `chat.db` unavailable | imsg returns retryable `-32002`; bridge backs off and retries. |
| Agent webhook timeout/error | Log + skip that reply (don't crash the stream); optionally retry. |
| Buffer overflow | Resume from `resume_after_rowid` per imsg's contract. |
| Send outcome uncertain (`may_have_completed`) | Don't auto‑retry (would duplicate); log for review. |
| iMessage activation fails in VM | Needs valid serial/MLB/MAC — Docker‑OSX generates them; retry activation. |

## Design choices worth knowing

- **Bridge on Linux, VM as transport** keeps the "Linux‑only, local" intent: the moving parts
  you control (bridge, agent, config) are all Linux. The VM is a black‑box iMessage relay.
- **stdlib‑only bridge** (`bridge.py` uses just `json`, `subprocess`, `urllib`, `threading`) —
  no pip install, easy to run anywhere and to audit.
- **Dedicated Apple ID** isolates the agent's identity from your personal account.
- **Group‑first but DM‑capable:** the bridge filters by `is_group` but can be told to also
  handle DMs (`group_only: false`).

## Alternatives baked into the design

- **BlueBubbles instead of imsg:** swap the bridge's transport for BlueBubbles' REST +
  webhook endpoints. Same overall shape (VM → transport → Linux bridge → agent).
- **Bridge inside the VM:** if you want a single container, run `bridge.py` inside the macOS
  VM and drop the SSH layer. Slightly less "Linux‑hosted," slightly simpler.