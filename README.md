# iMessage Bridge — Linux‑hosted, no physical Mac, group‑chat ready

A **simple, local** way to run an AI agent (like Claude) over **iMessage group chats** for
~20 people, with the agent having **its own Apple ID** — and **no Mac hardware required**.

## The idea in one picture

```
        ┌──────────────────────────── Linux host (your machine) ────────────────────────────┐
        │                                                                                     │
        │   ┌──────────────┐   SSH (port 50922)   ┌─────────────────────────────────────┐    │
        │   │  bridge.py   │ ───────────────────► │  macOS VM  (Docker-OSX / QEMU-KVM)  │    │
        │   │  (this repo) │ ◄─────────────────── │  • signed in w/ DEDICATED Apple ID  │    │
        │   └──────┬───────┘   imsg rpc (JSON)    │  • Messages.app                     │    │
        │          │                              │  • imsg CLI (watch / send / rpc)    │    │
        │          │ HTTP webhook                 └─────────────────────────────────────┘    │
        │          ▼                                                                         │
        │   ┌──────────────┐                                                                  │
        │   │  AI agent    │  (Claude / any model)  — decides the reply                       │
        │   └──────────────┘                                                                  │
        └─────────────────────────────────────────────────────────────────────────────────────┘

  20 people in one iMessage group  →  message lands in chat.db  →  imsg streams it  →
  bridge.py forwards to the agent  →  agent replies  →  bridge.py sends back via imsg
```

**Why a VM?** Linux cannot talk iMessage natively (Apple has no public server API). The
lightweight, fully‑local answer is a **macOS VM on your Linux box** running **imsg**, with a
tiny **bridge daemon on Linux** that moves messages between iMessage and your agent.

## Why this is the "good, simple" choice

| Requirement | How this meets it |
|---|---|
| **No Mac at all** | macOS runs as a VM (Docker‑OSX) on your existing Linux server. No Apple hardware. |
| **Linux only** | The host, the bridge, and the agent all live on Linux. The VM is just the iMessage transport. |
| **Runs locally** | Everything is self‑hosted on your machine. No SaaS, no per‑message fees. |
| **20‑person group chat** | iMessage groups hold **32** (all‑Apple) / **20** (mixed). imsg is group‑aware (`is_group`, `participants`, `--chat-id` sends). |
| **Its own Apple ID** | Sign the VM into a **dedicated Apple ID** so the agent is its own identity and your personal account is never at risk. |
| **Connect an AI agent** | The bridge forwards every inbound message to an **agent webhook** and sends the reply back. Works with Claude, GPT, or any model. |

## Quick start (5 steps)

1. **Start the macOS VM** — `./scripts/setup-vm.sh` (Docker/compose) **or** `./scripts/run-podman.sh` (Podman, no Docker)
2. **Sign in** — VNC into the VM, create/sign in with a **dedicated Apple ID**, enable iMessage in Messages.
3. **Install imsg in the VM** — `scripts/install-imsg-in-vm.sh` (grants Full Disk Access + Automation).
4. **Create the group** — add the bot's Apple ID + your ~19 people to an iMessage group (or `imsg chat-create`).
5. **Run the bridge** — copy `bridge/config.example.json` → `config.json`, point `agent_webhook_url` at an agent adapter (OpenCode + Hermes examples in `bridge/agents/`), then `python3 bridge/bridge.py`.

Full walkthrough: [`docs/setup-guide.md`](docs/setup-guide.md)

## Lighter alternative: rustpush (no VM)

If you'd rather skip the VM entirely, the repo also documents a **Linux-native** path using
[rustpush](https://github.com/OpenBubbles/rustpush) — it registers your process as an Apple
device and speaks iMessage directly. Fabricate the required hardware identity from public data
with `scripts/generate_hw_ids.py` (see [`rustpush/README.md`](rustpush/README.md)). Trade-off:
private-protocol risk + Contact Key Verification must be off, but no macOS and a much smaller
footprint. Full comparison in [`docs/findings.md`](docs/findings.md).

## What's in this folder

```
imessage-bridge/
├── README.md                  ← you are here
├── docs/
│   ├── findings.md            ← research: every option considered + why this won
│   ├── architecture.md        ← the design, data flow, scaling to 20, failure modes
│   ├── setup-guide.md         ← step‑by‑step: VM → Apple ID → imsg → bridge → agent
│   ├── vm-tuning.md           ← making the VM lighter (resources, services, headless)
│   └── agent-integration.md   ← webhook contract + connecting Hermes / OpenCode
├── infra/
│   ├── docker-compose.yml     ← macOS VM (Docker-OSX)
│   └── .env.example
├── bridge/
│   ├── bridge.py              ← working daemon (stdlib only, no pip deps)
│   ├── config.example.json    ← copy to config.json and edit
│   └── agents/                ← example webhook→agent adapters (OpenCode, Hermes)
├── rustpush/
│   ├── README.md              ← Linux-native (no VM) path + identity→OSConfig mapping
│   └── hardware-identity.example.json
├── scripts/
│   ├── setup-vm.sh            ← bootstrap the VM (Docker/compose)
│   ├── run-podman.sh          ← bootstrap the VM with Podman (no Docker)
│   ├── install-imsg-in-vm.sh  ← install imsg inside the VM over SSH
│   └── generate_hw_ids.py     ← fabricate an Apple hardware identity (rustpush)
└── .gitignore
```

## The one trade‑off to know

You're running macOS in a VM, so you own a few things a hosted API would hide:
keeping the VM **running and signed in**, and occasional **iMessage activation** hiccups
(a VM needs a valid serial/MLB/MAC — Docker‑OSX generates these for you). Details + fixes
are in [`docs/setup-guide.md`](docs/setup-guide.md#troubleshooting). In exchange you get
**zero running costs**, **full control**, and **your own Apple ID**.

> Prefer zero VM maintenance and don't mind a monthly fee? A hosted iMessage API
> (Sendblue, Blooio, Claw Messenger) also does group chats — but it's cloud‑dependent and
> the "own Apple ID" story is weaker. See [`docs/findings.md`](docs/findings.md) for the
> full comparison.