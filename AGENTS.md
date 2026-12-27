# AGENTS.md

cider — a Linux-only, single-binary iMessage bridge: `cider init` fabricates a device
identity, `cider run` (the default) signs into Apple, registers the device, and forwards
group-chat messages to an AI agent webhook.

## Build & test

- `./build.sh` is the canonical entrypoint: shallow-clones rustpush into `vendor/`
  (pinned rev in `vendor/RUSTPUSH_REV`), applies `patches/*.patch`, stamps FairPlay
  certs into `vendor/rustpush/certs/fairplay/`, installs build tools, then
  `cargo build --release`. `./build.sh --check` runs only `cargo check`.
- Quick loop: `cargo build && cargo test --bin cider` — 6 tests, and one of them
  (`mac_identity_provisions_anisette_machine_id`) makes **live network calls** to
  Apple's GSA, so it needs connectivity, not just a toolchain.
- NixOS: wrap the toolchain, e.g.
  `nix-shell -p protobuf gnumake clang cmake pkg-config --run 'cargo build'`.
  bindgen needs `LIBCLANG_PATH` pointed at a dir containing `libclang.so*`; build.sh
  auto-detects this, including inside `/nix/store`.
- `build.rs` emits `-Wl,--allow-multiple-definition` and `-l atomic`: qemu/unicorn and
  zlib both define a global `crc32`, and qemu's 128-bit atomics need libatomic.
  Don't remove these link args.

## Vendor patch flow (the biggest gotcha)

- `vendor/` is gitignored and never committed. All vendor edits live in
  `patches/{rustpush,apple-private-apis,open-absinthe}.patch`, applied idempotently by
  build.sh via `git apply` (it reverse-checks for already-applied patches).
- If you edit vendored code, regenerate the matching patch (`git -C <vendor-dir> diff`)
  and verify with `git apply --check` against the pinned base — otherwise a fresh clone
  silently loses the change.

## Architecture & runtime ordering

- Flat `src/` (module map is in the `main.rs` header). `transport.rs` (~1500 lines) is
  the heart: sign-in loop, re-provisioning, IDS/APNs registration, inbound pump, send.
  `engagement.rs` decides WHEN the bot talks (wake word / inline reply to the bot / DM +
  a sliding conversation window); `security.rs` decides WHO may talk (owner addresses are
  auto-pulled from the account + `allowed_senders` restricts who triggers the webhook).
- Config lives in `config.yaml` (path via `CIDER_CONFIG`, default `./config.yaml`); env
  vars override the file (every legacy `CIDER_*` key keeps working). Precedence:
  env > yaml > built-in default; a malformed yaml is a hard error (`deny_unknown_fields`).
- Order matters at runtime: `keystore::init` must run **before** any rustpush key
  operation (else it panics "GLOBAL not initialized"), and the rustls crypto provider
  must be pinned **before** any TLS config is built (both `ring` and `aws-lc-rs` are in
  the dependency graph; rustls 0.23 panics without an explicit choice). cider pins
  `aws_lc_rs` — the non-deprecated provider with post-quantum hybrid key exchange
  (ring's `default_provider()` is deprecated for lacking PQ support).
- Anisette is in-process (ClearADI) under the `remote-clearadi` feature:
  `DefaultAnisetteProvider = ClearADIClient`. The provider is built once, outside the
  retry loop, bound to the hardware UDID. On a restart it **reuses** the persisted machine
  record (`anisette/state.plist`) when present, so the device keeps one coherent story and
  the persisted session material stays bound to the same machine (the silent `apptokens`
  mint depends on that binding); only on `-29004`/`-80044`/`-80045` (identity refusal) does
  it re-provision a fresh ADI machine against the same stable device identity (the
  re-provision path drops `state.plist` first); transient errors retry the same machine.
- Agent webhook contract: each *engaging* inbound message is POSTed as JSON (incl.
  `is_owner` + `owner_addresses` so the agent can weigh whose instructions to trust); a
  reply of `{"text": ...}`, `{"reply": ...}`, `{"message": ...}`, or a bare string is sent
  back over iMessage. The pump also sends delivery/read receipts (c=101/102, config-gated
  under `receipts:`) for every received message so senders see the daemon got it —
  independent of engagement. See `docs/agent-integration.md` and `examples/*.py`.

## Conventions & invariants

- Apple credentials are **never** read from env — they're typed at `/dev/tty` during the
  one-time interactive sign-in. Later runs resume unattended from `CIDER_STATE_DIR`
  (default `~/.local/share/cider`: `account.plist`, `cider-handle`, `anisette/`, etc.).
- **Resume is three linear decisions**, each just the one invariant applied in order —
  *the persisted session is only valid for the machine it was issued for; change the
  machine and the session must be re-bound* (`signin_attempt` in `transport.rs`):
  1. **Session exists?** No → full GSA SRP + 2FA sign-in. Yes → 2.
  2. **Machine unchanged since it issued?** The session records the anisette machine
     (`machine_id` = the ADI `mid` from `X-Apple-I-MD-M`) it was bound to; compare with
     what the anisette client presents now. Changed (or never recorded) → re-bind via a
     silent credential re-login (no password prompt; a 2FA code only if Apple asks).
     Unchanged → 3.
  3. **PET fresh?** Yes → use it (silent). No → mint one via the lightweight GSA
     `apptokens` operation (one round trip reusing the session key / cookie /
     GsIdmsToken persisted in `account.plist`, no SRP handshake, no 2FA); a mint that
     fails falls back to the silent re-login. A re-login that lands on a 2FA challenge is
     driven through the same state machine (`drive_login_state`).
  The 2FA prompt itself is a blocking `/dev/tty` read with no timeout, but unattended
  restarts normally avoid it entirely.
- Identity invariant: exactly one user-selected address, persisted in the state dir's
  `cider-handle` file; re-prompt if the persisted selection becomes unreachable.
  IDS registration error `6009` → stop retrying and notify (account isn't iMessage-ready).
- `hardware-identity.json` lives in the state dir and is fabricated automatically on first
  run (`cider init` optionally pre-fabricates one with a chosen model/seed); the model flows
  into client-info/NAC/activation/registration, so regenerating it breaks device continuity —
  reuse the persisted file across sign-ins (that's the default).
- License: cider is GPL-3.0; code adapted from imsg is MITNC-1.0 ("MIT + NO CLAUDE") —
  keep attribution when modifying adapted code.
- Git: commit locally; push to origin only when the user asks. `SSH_AUTH_SOCK` is unset
  in the default shell — resolve the agent socket holding an identity from
  `~/.ssh/agent/s.*` before pushing.

## References

- `docs/findings.md` — hard-won protocol knowledge; `docs/architecture.md`,
  `docs/setup-guide.md`, `docs/bridge-guide.md`; per-endpoint research docs
  (`docs/409-*`, `docs/503-*`, `docs/5008-*`).
- `.cargo/config.toml` sets `git-fetch-with-cli = true` (cargo uses system git for git
  dependencies).
