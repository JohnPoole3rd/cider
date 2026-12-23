# iMessage Bridge — Linux-native, no Mac/VM, group-chat ready

A **simple, local** way to run an AI agent (like Claude) over **iMessage group chats** for
~20 people, with the agent having **its own Apple ID** — **no Mac, no VM, no macOS**.

It's **one Rust binary**. `rustpush-bridge init` fabricates a device identity; `rustpush-bridge
run` signs into Apple, forwards every inbound group message to your agent's webhook, and sends
the agent's reply back over iMessage.

## The idea in one picture

```
        ┌──────────────────────────── Linux host (your machine) ────────────────────────────┐
        │                                                                                     │
        │   iMessage group  ◄──────────►  rustpush-bridge  ◄──────────►  your AI agent        │
        │   (≈20 people)                  (one Rust binary)                (webhook)          │
        │                            init: fabricate a device                   │             │
        │                            run:  sign in, receive, filter,            │             │
        │                                  POST to webhook, send reply           │             │
        │                                          ▲                              │             │
        │              (Apple APNs + IDS protocols) └──────── {"text": "..."} ────┘             │
        │                                          no Mac, no VM                               │
        └─────────────────────────────────────────────────────────────────────────────────────┘

  20 people in one iMessage group → rustpush-bridge receives it → POSTs to your agent webhook
  → agent replies {"text": "..."} → rustpush-bridge sends it back over iMessage
```

**Why rustpush?** Linux can't talk iMessage natively (Apple has no public server API).
[rustpush](https://github.com/OpenBubbles/rustpush) implements Apple's private protocols
(APNs, IDS, iMessage), so a plain Linux process can register as an Apple device and send/
receive — **no macOS, no VM**. `rustpush-bridge` wraps it and adds the agent webhook.

## Why this is the "good, simple" choice

| Requirement | How this meets it |
|---|---|
| **No Mac at all** | rustpush speaks Apple's protocols directly from Linux. No Apple hardware, no VM. |
| **Linux only** | One Rust binary lives on Linux; the agent can be anywhere. |
| **Runs locally** | Everything is self-hosted on your machine. No SaaS, no per-message fees. |
| **20-person group chat** | iMessage groups hold **32** (all-Apple) / **20** (mixed). rustpush is group-aware. |
| **Its own Apple ID** | Sign into a **dedicated Apple ID** so the agent is its own identity. |
| **Connect an AI agent** | The bridge POSTs every inbound message to an **agent webhook**. Works with Claude, OpenCode, Hermes, or any model. |
| **Fully Rust** | The bridge is a single binary — `init` + `run`. No Python, no subprocesses to manage. |

## Quick start (5 steps)

1. **Build** — `cd rustpush && ./build.sh` (vendors rustpush, generates FairPlay certs, compiles `rustpush-bridge`).
2. **Fabricate a device identity** — `./target/release/rustpush-bridge init --seed mybot` (writes `hardware-identity.json`; **keep it stable**, don't regenerate between sign-ins).
3. **Sign in + run** — `IMESSAGE_AGENT_WEBHOOK_URL=http://localhost:8080/imessage ./target/release/rustpush-bridge run`. First run prompts at the TTY for a **dedicated Apple ID** + password (+ 2FA); later runs reload persisted state.
4. **Create the group** — add the bot's Apple ID + your ~19 people to an iMessage group.
5. **Wire the agent** — point `IMESSAGE_AGENT_WEBHOOK_URL` at your agent (OpenCode + Hermes examples in `examples/`).

Full walkthrough: [`docs/setup-guide.md`](docs/setup-guide.md)

## What's in this folder

```
imessage-bridge/
├── README.md                  ← you are here
├── docs/
│   ├── findings.md            ← research: every option considered (incl. the VM route)
│   ├── architecture.md        ← the design, data flow, scaling to 20, failure modes
│   ├── setup-guide.md         ← step-by-step: identity → build → sign-in → group → webhook → agent
│   └── agent-integration.md   ← webhook contract + connecting Hermes / OpenCode
├── examples/                  ← optional agent-side webhook receivers (OpenCode, Hermes)
└── rustpush/                  ← the bridge: ONE Rust program wrapping rustpush
    ├── Cargo.toml             ← path deps on the vendored rustpush (remote-anisette-v3)
    ├── build.sh               ← vendor rustpush + generate FairPlay certs + cargo build
    ├── README.md              ← bridge guide + identity→OSConfig mapping
    ├── hardware-identity.example.json
    └── src/
        ├── main.rs            ← CLI: `init` (fabricate identity) | `run` (the daemon)
        ├── identity.rs        ← the fabricated hardware identity + its generator
        ├── config.rs          ← runtime settings (env)
        ├── os_config.rs       ← the OSConfig impl: "what device am I?"
        ├── transport.rs       ← sign-in, registration, inbound pump, send
        └── agent.rs           ← the webhook client (POST inbound → agent, reply → iMessage)
```

## The one trade-off to know

rustpush uses Apple's **private** protocols, so you own a few things a hosted API would hide:
keeping the **bridge running and signed in**, and the risk that Apple could change the
protocol (the bot's dedicated Apple ID makes this low-stakes — your personal account is never
at risk). You'll also need **Contact Key Verification disabled** on the bot's Apple ID. Details
+ fixes are in [`docs/setup-guide.md`](docs/setup-guide.md#troubleshooting). In exchange you get
**zero running costs**, **full control**, **no Mac/VM**, and **your own Apple ID**.

> Prefer a battle-tested transport and don't mind running a VM? A **macOS VM + imsg** route is
> also documented in [`docs/findings.md`](docs/findings.md) — same webhook contract, heavier
> footprint. Hosted APIs (Sendblue, Blooio, Claw) are the zero-ops alternative.