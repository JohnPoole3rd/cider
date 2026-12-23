# iMessage Bridge — Linux-native, no Mac/VM, group-chat ready

A **simple, local** way to run an AI agent (like Claude) over **iMessage group chats** for
~20 people, with the agent having **its own Apple ID** — **no Mac, no VM, no macOS**.

## The idea in one picture

```
        ┌──────────────────────────── Linux host (your machine) ────────────────────────────┐
        │                                                                                     │
        │   ┌────────────────────┐   JSON lines (stdio)   ┌──────────────────────────────┐   │
        │   │  rustpush sidecar  │ ◄───────────────────► │  Apple iMessage servers       │   │
        │   │  (registered as an │                       │  (APNs + IDS, private proto)  │   │
        │   │   Apple device)    │                       └──────────────────────────────┘   │
        │   └─────────┬──────────┘                                                          │
        │             │ inbound messages                             replies                 │
        │             ▼                                                                   │
        │   ┌──────────────┐   HTTP webhook      ┌──────────────┐                          │
        │   │  bridge.py   │ ──────────────────► │  AI agent    │  (Claude / OpenCode /    │
        │   │  (this repo) │ ◄────────────────── │  (any model) │   Hermes / your own)     │
        │   └──────────────┘     {"text": "..."} └──────────────┘                          │
        │                                                                                     │
        └─────────────────────────────────────────────────────────────────────────────────────┘

  20 people in one iMessage group  →  rustpush sidecar receives it  →  bridge.py forwards to
  the agent  →  agent replies  →  bridge.py sends back through the sidecar
```

**Why rustpush?** Linux can't talk iMessage natively (Apple has no public server API).
[rustpush](https://github.com/OpenBubbles/rustpush) implements Apple's private protocols
(APNs, IDS, iMessage), so a plain Linux process can register as an Apple device and send/
receive — **no macOS, no VM**. A tiny **bridge daemon** moves messages between the sidecar
and your agent.

## Why this is the "good, simple" choice

| Requirement | How this meets it |
|---|---|
| **No Mac at all** | rustpush speaks Apple's protocols directly from Linux. No Apple hardware, no VM. |
| **Linux only** | The sidecar, the bridge, and the agent all live on Linux. |
| **Runs locally** | Everything is self-hosted on your machine. No SaaS, no per-message fees. |
| **20-person group chat** | iMessage groups hold **32** (all-Apple) / **20** (mixed). rustpush is group-aware. |
| **Its own Apple ID** | Sign the sidecar into a **dedicated Apple ID** so the agent is its own identity. |
| **Connect an AI agent** | The bridge forwards every inbound message to an **agent webhook**. Works with Claude, OpenCode, Hermes, or any model. |

## Quick start (5 steps)

1. **Fabricate a hardware identity** — `python3 scripts/generate_hw_ids.py --seed mybot --out rustpush/hardware-identity.json` (rustpush presents your process as an Apple device; you supply the IDs).
2. **Build the rustpush sidecar** — `cd rustpush && ./build.sh` (a ready-made Rust program wrapping rustpush; see [`rustpush/README.md`](rustpush/README.md)). Sign it into a **dedicated Apple ID** once.
3. **Create the group** — add the bot's Apple ID + your ~19 people to an iMessage group.
4. **Run the bridge** — copy `bridge/config.example.json` → `config.json`, set `transport_cmd` (your sidecar) + `agent_webhook_url`, then `python3 bridge/bridge.py`.
5. **Wire the agent** — point the webhook at an agent adapter (OpenCode + Hermes examples in `bridge/agents/`).

Full walkthrough: [`docs/setup-guide.md`](docs/setup-guide.md)

## What's in this folder

```
imessage-bridge/
├── README.md                  ← you are here
├── docs/
│   ├── findings.md            ← research: every option considered (incl. the VM route)
│   ├── architecture.md        ← the design, data flow, scaling to 20, failure modes
│   ├── setup-guide.md         ← step-by-step: identity → sidecar → sign-in → group → bridge → agent
│   └── agent-integration.md   ← webhook contract + connecting Hermes / OpenCode
├── bridge/
│   ├── bridge.py              ← working daemon (stdlib only, no pip deps)
│   ├── config.example.json    ← copy to config.json and edit
│   └── agents/                ← example webhook→agent adapters (OpenCode, Hermes)
├── rustpush/                  ← the sidecar: ONE Rust program wrapping rustpush
│   ├── Cargo.toml             ← path deps on the vendored rustpush (remote-anisette-v3)
│   ├── build.sh               ← install protoc + `cargo build --release`
│   ├── README.md              ← sidecar guide + identity→OSConfig mapping
│   ├── hardware-identity.example.json
│   └── src/                   ← main / config / os_config / protocol / transport
├── scripts/
│   └── generate_hw_ids.py     ← fabricate an Apple hardware identity (rustpush)
└── .gitignore
```

## The one trade-off to know

rustpush uses Apple's **private** protocols, so you own a few things a hosted API would hide:
keeping the **sidecar running and signed in**, and the risk that Apple could change the
protocol (the bot's dedicated Apple ID makes this low-stakes — your personal account is never
at risk). You'll also need **Contact Key Verification disabled** on the bot's Apple ID. Details
+ fixes are in [`docs/setup-guide.md`](docs/setup-guide.md#troubleshooting). In exchange you get
**zero running costs**, **full control**, **no Mac/VM**, and **your own Apple ID**.

> Prefer a battle-tested transport and don't mind running a VM? A **macOS VM + imsg** route is
> also documented in [`docs/findings.md`](docs/findings.md) — same webhook contract, heavier
> footprint. Hosted APIs (Sendblue, Blooio, Claw) are the zero-ops alternative.
