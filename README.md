<div align="center">

# 🍎 cider

**The Linux-native iMessage bridge — no Mac, no VM, group-chat ready.**

Run an AI agent over iMessage group chats for ~20 people, with the agent on **its own identity** —
either a spare address/number on your existing Apple account, or a brand-new Apple ID (see the
[setup guide](docs/setup-guide.md) for both routes).
One Rust binary: `cider init` fabricates a device identity, `cider run` signs in and bridges every
message to your agent's webhook.

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)
![Rust](https://img.shields.io/badge/rust-1.95%2B-orange.svg)
![Platform](https://img.shields.io/badge/platform-Linux-lightgrey.svg)
![Dependencies](https://img.shields.io/badge/deps-single%20binary-success.svg)

</div>

---

## How it works

```
    iMessage group             cider                your AI agent
    (≈20 people)    ◄───────────────►  ◄───────────────►   (webhook)
                    one Rust binary

    cider init   →  (optional) customize the fabricated device identity
    cider run    →  fabricate an identity if none exists → sign in → receive
                    → filter → POST to webhook → send reply

    speaks Apple's APNs + IDS protocols   ·   no Mac, no VM
```

Linux can't talk iMessage natively (Apple has no public server API), so **cider** wraps
[rustpush](https://github.com/OpenBubbles/rustpush), which implements Apple's private protocols
(APNs, IDS, iMessage). A plain Linux process registers as an Apple device and sends/receives —
**no macOS, no VM**. Sign-in is built to be resilient: transient Apple refusals (rate limits,
5xx errors, device-identity mismatches) are retried automatically with a freshly provisioned
identity, so one `cider run` doesn't need babysitting.

## Why cider

| Requirement | How cider meets it |
|---|---|
| **No Mac at all** | rustpush speaks Apple's protocols straight from Linux — no hardware, no VM. |
| **Linux only** | one Rust binary lives on Linux; the agent can be anywhere. |
| **Runs locally** | self-hosted on your machine — no SaaS, no per-message fees. |
| **20-person groups** | iMessage holds **32** (all-Apple) / **20** (mixed); cider is group-aware. |
| **Its own identity** | a spare address/number on your Apple account, or a dedicated Apple ID — never your personal one. |
| **Connect any agent** | POSTs each message to a webhook — Claude, OpenCode, Hermes, anything. |
| **Fully Rust** | a single binary (`init` + `run`); no Python, no subprocesses to manage. |

## Quick start

```bash
# 1. build — vendors rustpush, generates FairPlay certs, compiles the binary
./build.sh

# 2. sign in + bridge (first run prompts at the TTY for Apple ID + password + 2FA;
#    the device identity is fabricated automatically on first run)
CIDER_AGENT_WEBHOOK_URL=http://localhost:8080/imessage \
  ./target/release/cider run
```

Settings live in `config.yaml` — copy [`config.example.yaml`](config.example.yaml) for a
commented template (every key optional; env vars override).
Then add the bot's address to an iMessage group and point the webhook at your agent.
Full walkthrough: [`docs/setup-guide.md`](docs/setup-guide.md).

## What's in the box

```
cider/
├── README.md                  ← you are here
├── LICENSE                    ← GPL-3.0
├── Cargo.toml                 ← path deps on the vendored rustpush (remote-clearadi)
├── build.rs                   ← linker glue for the vendored C deps (open-absinthe/qemu)
├── build.sh                   ← vendor rustpush + apply patches + FairPlay certs + cargo build
├── hardware-identity.example.json  ← shape of the device identity (auto-fabricated in the state dir)
├── config.example.yaml          ← commented config template; copy to config.yaml
├── certs/fairplay-identity/   ← FairPlay (Apple-chain) identity used at albert activation
├── patches/                   ← deltas onto the vendored repos (rustpush / apple-private-apis / open-absinthe)
├── docs/
│   ├── findings.md            ← research: every option considered (incl. the VM route)
│   ├── architecture.md        ← the design, data flow, scaling to 20, failure modes
│   ├── setup-guide.md         ← step-by-step: identity → build → sign-in → group → webhook → agent
│   ├── agent-integration.md   ← webhook contract + connecting Hermes / OpenCode
│   ├── bridge-guide.md        ← identity→OSConfig mapping + running the bridge
│   ├── reference-repos.md     ← how reference bridges solve sign-in / 2FA / anisette / state
│   ├── reference-repos-deep-analysis.md ← gap analysis + prioritized fixes (status-marked)
│   └── 409/503/5008-*-research.md ← root-cause notes: delegate + IDS cert failures
├── examples/                  ← optional agent-side webhook receivers (OpenCode, Hermes)
└── src/
    ├── main.rs                ← CLI: `init` (fabricate identity) | `run` (the daemon)
    ├── identity.rs            ← the fabricated hardware identity + its generator
    ├── config.rs              ← runtime settings (env)
    ├── os_config.rs           ← the OSConfig impl: "what device am I?"
    ├── keystore.rs            ← persistent plist-backed keystore for device keys
    ├── transport.rs           ← sign-in, registration, inbound pump, send
    └── agent.rs               ← the webhook client (POST inbound → agent, reply → iMessage)
```

## The one trade-off to know

rustpush uses Apple's **private** protocols, so you own a few things a hosted API would hide:
keeping the **bridge running and signed in**, and the risk that Apple could change the protocol
(the bot's separate identity makes this low-stakes — your everyday Messages stay untouched).
You'll also want **Contact Key Verification off** on the bot's Apple ID — it's opt-in and off by
default, so this is really just a sanity check. Details + fixes are
in [`docs/setup-guide.md`](docs/setup-guide.md#troubleshooting). In exchange you get **zero running
costs**, **full control**, **no Mac/VM**, and **the bot on its own identity**.

> Prefer a battle-tested transport and don't mind running a VM? A **macOS VM + imsg** route is also
> documented in [`docs/findings.md`](docs/findings.md) — same webhook contract, heavier footprint.
> Hosted APIs (Sendblue, Blooio, Claw) are the zero-ops alternative.

## License

GPL-3.0 — see [LICENSE](LICENSE).