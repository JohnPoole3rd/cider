# Reference Implementations — iMessage on Linux (research notes)

*Researched December 2026; updated December 25 with implementation outcomes (identity
alignment, `-29004` resolution, end-to-end sign-in verification). Clones live in
`~/upstream-refs/` (sibling to this repo). This doc complements [`findings.md`](./findings.md)
(overall strategy) by recording **how each reference project actually solves the same problem**,
so cider's decisions stay evidence-based and consistent — and so we stop re-deriving (or
contradicting) the same facts.*

Focus areas (the parts cider had to figure out): **sign-in / 2FA**, **anisette / device
identity / platform claim**, and **state / persistence**.

---

## Established facts (pin these down — do not re-litigate)

These are the conclusions the research below supports. They are recorded here so future
sessions don't contradict them:

1. **`-28248` is a per-*number* SMS quota/throttle**, keyed on the **destination phone
   number** — *not* the source IP, and *not* a "you need a trusted device" signal. Apple's
   GSA allows roughly ~4 verification SMS per hour per number; the window resets on its own
   (~1 hour). The remedy is **time-based backoff**, not an account/device change.
2. **SMS-only 2FA is a valid, supported path.** `PUT /auth/verify/phone` with
   `mode:"sms"` dispatches a code to the account's trusted phone number. **No Apple device
   sign-in is required.** (Confirmed: every reference repo treats "enter a code" as the
   universal 2FA step; none hard-requires a trusted device.)
3. **Retry pacing for the SMS trigger must match the quota window** (~an hour), not a few
   minutes. Hammering the endpoint every few seconds keeps the throttle alive and never
   dispatches a code.
4. **`jasonlaguidice/imessage` is the canonical Rustpush-Matrix** bridge. `jameswagar/imessage`
   is a **fork** of it (verified via GitHub API: jameswagar's `parent` = jasonlaguidice).
   Cite the former.
5. **Anisette re-provisioning forces a fresh 2FA.** Changing the anisette server (or wiping
   the cached ADI) re-provisions the machine identity, and Apple will ask for 2FA again.
   (Rustpush-Matrix documents this explicitly.) Relevant to cider's identity-rotation retry.
   Verified 2026-12-25: re-provisioning genuinely mints a fresh ADI — `X-Apple-I-MD`/`MD-M`
   change per attempt while `MD-LU`/device-id stay constant by design.
6. **`-29004` ("possible environment mismatch") is a crossed-identity failure.** GSA refuses
   the sign-in when the client environment declared at anisette *provisioning* differs from the
   one presented at *sign-in* (e.g. ADI minted for an `akd` client while grandslam claimed
   `AppleIDSettings`). The fix is to run the **whole** auth/anisette/GSA layer on a single
   client identity that the anisette server itself declares. Verified 2026-12-25: with the
   unified identity, GSA returns `ec: 0` and the full chain (SRP → 2FA → delegates → albert
   activation → APNs → IDS) completes.
7. **Cider's verified platform claim**: `MacBookPro13,3` / `Mac OS X 10.12.6 (16G29)` / `akd`
   client — `com.apple.AuthKit/1 (com.apple.akd/1.0)` bundle, UA
   `akd/1.0 CFNetwork/811.5.4 Darwin/16.7.0`. Originally cross-checked against the *live*
   `/v3/client_info` of the anisette pool servers (`ani3.stikstore.app`, `ani.sidestore.io`),
   which declare exactly this; cider now mints the ADI in-process (ClearADI) under this same
   claim. The same identity is used for ADI provisioning, grandslam `init`, and the `/auth/*`
   2FA endpoints.

---

## Repos surveyed

| Repo | Canonical URL | What it is | Stack | Relevance to cider |
|---|---|---|---|---|
| **rustpush** | github.com/OpenBubbles/rustpush | Core Rust library: Apple private protocols (APNs, IDS, iMessage, FaceTime, FindMy, CloudKit). Registers software *as an Apple device*. | Rust (lib) | **Vendored in cider** (the transport layer). |
| **apple-private-apis** | github.com/OpenBubbles/apple-private-apis | rustpush submodule: `icloud-auth` (GSA sign-in, SRP, 2FA) + `omnisette` (anisette). | Rust | **Vendored in cider** (sign-in/2FA layer). |
| **Rustpush-Matrix** | github.com/**jasonlaguidice**/imessage | Matrix-iMessage puppeting bridge on rustpush + mautrix-go bridgev2. | Go + Rust (uniffi→cgo FFI) | Closest "production" rustpush deployment; Linux + macOS. |
| **hermes-rustpush-imessage** | github.com/boobutler/hermes-rustpush-imessage | Hermes Agent platform plugin wrapping rustpush; local-only sidecar. | Python sidecar + UniFFI | Reference for **interactive sign-in UX** + state encryption. |
| **imsg** | github.com/ehmo/imsg | **Pure-Rust** iMessage client/CLI + 14-chapter protocol cookbook. No rustpush, no native Apple binaries. | Rust | The **no-rustpush contrast**: own GrandSlam SRP + ClearADI. |
| **hermes-imsg-cli** | github.com/promptclickrun/hermes-imsg-cli | Hermes Agent gateway plugin wrapping the `imsg` CLI (macOS). | Python | Reference for agent-gateway routing rules. |

> Clones: `~/upstream-refs/{rustpush, apple-private-apis, imessage, hermes-rustpush-imessage, imsg, hermes-imsg-cli}`.
> Note: `~/upstream-refs/imessage` was cloned from the **jameswagar fork**; the content matches
> the canonical jasonlaguidice repo. Re-clone from `jasonlaguidice/imessage` if you need upstream truth.

---

## Per-repo findings

### OpenBubbles/rustpush + apple-private-apis *(cider's vendored transport + sign-in)*

- **Sign-in / 2FA** (`icloud-auth/src/client.rs`): GSA SRP login → `login_email_pass` returns
  a `LoginState`. For 2FA it routes `NeedsSMS2FA | NeedsDevice2FA` through **two** triggers:
  - `send_2fa_to_devices()` — `GET /auth/verify/trusteddevice` (device push).
  - `send_sms_2fa_to_devices(phone_id)` — `PUT /auth/verify/phone` with `mode:"sms"` (SMS to the
    account's trusted number). cider's uncommitted work resolves the **real** phone number via
    `get_auth_extras().sms_target()` (supports both the singular `phoneNumber` object *and* the
    `trustedPhoneNumbers` array — Apple's current `/auth` returns the singular form).
  - Verification: `verify_sms_2fa` → `POST /auth/verify/phone/securitycode`.
- **Anisette / platform**: `omnisette` derives device-fingerprint headers (`X-Apple-I-MD`,
  `X-Apple-I-MD-M`) via cider's built-in **in-process ClearADI** provisioner (no third-party
  server: one-time GSA provisioning, then local per-request OTP). cider claims **MacBookPro13,3 /
  Mac OS X 10.12.6 (16G29) / `akd`** in `X-MMe-Client-Info` — the environment ClearADI
  provisions the ADI under (Apple's GSA provenance check requires the claimed platform to
  match the ADI-minting client; a crossed claim between provisioning and sign-in is what
  produced cider's systematic `-29004`, now resolved — established fact #6). The *same*
  `akd` identity (`client_app_name`/`client_bundle_id` = `com.apple.akd`, akd UA, akd
  `mme_client_info`) is used across anisette provisioning, GSA grandslam, and the `/auth/*` 2FA
  endpoints.
- **State**: persists `state.plist` (tokens, `adsid`, `dsid`, `spd`) under the state dir; signs
  in **once**, then re-registers. cider mirrors this (`CIDER_STATE_DIR`) and persists the full
  durable set — session (`account.plist`), device keys (`keystore.plist`), IDS identity
  (`ids-identity.bin`), activated APS state (`aps-state.plist`), chat-id registry (`chats.json`)
  — so restarts resume without re-auth + re-2FA.
- **cider's delta** (encoded in `patches/rustpush.patch` + `patches/apple-private-apis.patch` +
  `patches/open-absinthe.patch`, all regenerated + round-trip verified 2026-12-25):
  - **Throttle-aware SMS retry** — detect `-28248` / "sent to this phone number" and pace
    retries ~10 min apart over a ~50-min window (vs. the old ~3-min window that burned attempts
    while the number was still throttled). The SMS trigger fires exactly once, then hands to the
    2FA prompt; device-push stays best-effort.
  - **Unified `akd` identity** across provisioning + grandslam + `/auth/*` — fixes `-29004`
    (established fact #6).
  - **Resume without 2FA** — skip `login_email_pass` when the persisted session
    (`account.plist`) matches *and* the PET is usable within `RESUME_PET_GRACE` (30 min);
    otherwise re-auth.
  - **503 delegate fix** — `X-Apple-Frame-Id` header +
    `https://setup.icloud.com/setup/signin/v2/login` endpoint.
  - **409 fix** — ported upstream `open-absinthe` NAC emulation; `IMDAppleServices` fetched
    once and cached under `CIDER_STATE_DIR`; TLS via rustls (ring).
  - **PET-refresh-on-auth-failure + re-auth** minting a fresh machine identity, with an internal
    re-provisioning retry loop (max 6: rotate server → wipe ADI → progressive backoff).
  - **Sign-in diagnostics** in `login_email_pass` — per-attempt `grandslam env:` line
    (client-info/UA/ADI headers) + full request dump (every `gsa_headers` entry + complete
    XML-plist body).
  - **omnisette WS timeout** — anisette provisioning WebSocket reads bounded by 20 s; timeout →
    retryable `WsError`, premature close → retryable `IOError`, so the caller rotates servers
    instead of hanging.

### jasonlaguidice/imessage — Rustpush-Matrix *(canonical)*

- **Shape**: Matrix-iMessage puppeting bridge. rustpush (Apple side) + mautrix-go bridgev2
  (Matrix side). Go + Rust via uniffi→cgo FFI (`pkg/rustpushgo/`). **AGPL-3.0.**
- **Platforms**: **Linux** (hardware key extracted once from a Mac, or the *External Key* flow)
  and **macOS 13+ on Apple Silicon** (native, no key, no NAC relay). Contact Key Verification
  **must be disabled** on the Apple ID.
- **Sign-in / 2FA**: bot-DM driven (`login`). Prompts: **Apple ID → password → 2FA (if needed) →
  handle selection**. 2FA is the universal "enter a code" step (device push and/or SMS); no
  trusted-device hard requirement.
- **Anisette / platform** (Linux): fetches anisette from a **remote server** — new installs
  provision on `https://new.ani.sidestore.io`; an existing identity keeps the server that
  provisioned it (recorded in an `anisette_server` file **next to `state.plist`**, under
  `anisette_<device id>/` in `$XDG_DATA_HOME/mautrix-imessage`). Override with
  `IMESSAGE_ANISETTE_URL`; **changing it re-provisions and Apple asks for 2FA again**
  (→ Established fact #5).
- **State**: `state.plist` + per-device anisette dir + `anisette_server` marker. CloudKit
  history backfill, Keychain join (`keychain-join`) optional.
- **Notable extras**: SMS forwarding, group chats, tapbacks/reactions, edits, FaceTime call
  notices, iOS 18 Focus/DND (StatusKit), iCloud Shared Albums. Build needs **Rust ≥ 1.95**
  (rustpush uses `atomic_try_update`). Go-toolchain LTO quirk worked around via
  `scripts/strip-bitcode.sh`.

### boobutler/hermes-rustpush-imessage *(Hermes plugin — sign-in UX + state encryption reference)*

- **Shape**: thin, local-only Hermes platform plugin. Python sidecar + UniFFI bindings over a
  mode-0600 Unix socket. Does **not** control Messages.app / Accessibility / SIP, and routes
  nothing through a third-party relay. **MIT.**
- **Sign-in / 2FA** (`scripts/local_account_setup.py`): reads **Apple ID, password, and 2FA code
  from a real TTY with echo off** (`getpass`) — *never* argv/env (same principle as cider).
  Flow: `login_start` → if `needs_2fa()`, prompt *"Approve the sign-in on a trusted device, then
  enter the code here"* → `submit_2fa(code)`. **Key takeaway:** it *assumes* a device-push code
  but the code-entry path is the same universal step — SMS is an equally valid delivery.
- **Error taxonomy** (useful for cider's `is_retryable_signin`): classifies failures into stable
  codes — `apple_rate_limited` (matches `rate`/`too many`/`-22406`), `verification_failed`
  (`2fa`/`verification`/`code`), `anisette_unavailable` (`anisette`/`aoskit`/`-45070`),
  `ids_rejected` (6004/6005), `imessage_disabled` (6009), `missing_pet`, `bad_credentials`,
  `network_or_apple_service`. **Confirms rate-limiting + anisette-unavailable are expected,
  recoverable categories** — aligns with cider's retry/backoff design.
- **Anisette / platform**: macOS 12+ with SIP enabled. When native AOSKit headers are
  unavailable, falls back to a **third-party anisette-v3 metadata service** (SideStore,
  `https://ani.sidestore.io`) + a **separate local provisioning cache** (`rustpush-anisette`).
  The anisette provider never sees the Apple ID / password / 2FA code.
- **State**: `account-state.enc` + `aps-state.enc` — **Keychain-encrypted**; a random
  state-encryption key is stored in the login **Keychain** (not beside the ciphertext). State dir
  is mode `0700`, refuses to overwrite existing encrypted state. Strong model for cider's
  at-rest protection of `state.plist`.

### ehmo/imsg *(pure-Rust contrast — no rustpush)*

- **Shape**: standalone Rust CLI + library + **14-chapter protocol cookbook** (`docs/`).
  Reimplements the Apple iMessage stack in pure Rust — **no native Apple binaries, no emulators**.
  **MITNC-1.0.**
- **Protocol layers** (own modules in `src/`): ClearADI anisette (`adi_*.rs`,
  `adi_provision.rs` via `gsa.apple.com/grandslam/GsService2/lookup`), NAC/Absinthe v5/v7
  (`nac*.rs`), **GrandSlam SRP-6a + 2FA** (`grandslam.rs`), MME tokens (`mme.rs`), Albert APNs
  (`apns.rs`), packed courier, IDS registration with BAA headers, PQ3/Tetra, MMCS attachments,
  CloudKit PCS, Key Transparency, SenderKey, StatusKit.
- **Sign-in / 2FA**: `imsg setup` wizard provisions anisette, signs in with 2FA, mints certs,
  enrolls APNs, registers the device. 2FA is again the universal code-entry step.
- **Hardware caveat (the one Apple-hardware touchpoint)**: a **one-time Secure Enclave BAA
  signing** during `id-register` (~once per 90 days). After `ids_cert.der` is issued, all daily
  ops run in pure Rust on **Linux/macOS/BSD**. Options: spare jailbroken iPhone/iPad dongle, a
  dedicated Apple Silicon/T2 Mac mini (SIP/AMFI off), or a 5-min temporary SIP toggle.
  **Registers as a separate independent device** — never touches Messages.app or
  `identityservicesd`.
- **State**: files mode `0600` in `$IMSG_STATE_DIR` (or `~/.imsg-state` / `$XDG_DATA_HOME/imsg`).
- **Why it matters for cider**: proves the **rustpush-free** path is viable — if cider ever needs
  to escape rustpush's private-protocol/SSPL constraints, imsg's module layout is a blueprint.
  But imsg still needs a *one-time* hardware BAA signature, whereas cider's fabricated-identity +
  remote-anisette approach needs **no Apple hardware at all** (a genuine cider advantage).

### promptclickrun/hermes-imsg-cli *(agent-gateway routing reference)*

- **Shape**: standalone Hermes Agent gateway plugin for iMessage + SMS on macOS, wrapping the
  local `imsg` CLI. Registers platform name `imsg` via Hermes' stock plugin API.
- **Routing invariant** (the useful bit): inbound replies return to the **exact Messages chat
  rowid** that produced the inbound message — the plugin never interprets an Apple Messages
  thread. Ordinary text prefers a bridge RPC `send` (when advertised), else `imsg send
  --chat-id`. Explicit SMS/attachment sends stay on `imsg send`.
- **Rules engine**: `allow` / `deny` / `prompt` / `silent_drop`, separate DM + group allowlists,
  participant/mention gates, identity aliases, read receipts, out-of-process delivery for cron /
  `send_message`.
- **SMS**: requires iPhone **Text Message Forwarding**. (macOS-centric; contrast with cider's
  Linux-native rustpush approach.)
- **Why it matters for cider**: a clean model for **agent-agnostic webhook routing + per-chat
  allowlists**, which cider's `CIDER_AGENT_WEBHOOK_URL` forwarding can mirror.

---

## Cross-cutting patterns (what every repo converges on)

1. **Sign-in is always** Apple ID → password → 2FA code, read from a **TTY with echo off**
   (never env/argv). cider already does this. ✅
2. **2FA delivery is device-push and/or SMS**; the *code-entry* step is universal. **No repo
   hard-requires a trusted device** — SMS-only is a first-class path. ✅ (validates cider's goal)
3. **Rate-limiting / throttling is expected and recoverable** — handle it with **backoff**, not by
   demanding account changes. (hermes even has an `apple_rate_limited` category.) ✅
4. **Anisette is minted in-process** (cider's built-in ClearADI provisioner: local crypto, a
   one-time GSA provisioning exchange, **no third-party server, and credentials never leave
   the machine**). The claimed platform must match the ADI-minting client — cider claims
   `MacBookPro13,3` / `Mac OS X 10.12.6` / `akd`, the same identity ClearADI provisions
   under (originally verified against the pool servers' own `/v3/client_info` declarations). ✅
5. **Persist session state** (`state.plist` / encrypted account state / tokens) so restarts skip
   re-auth + re-2FA. Re-provisioning anisette *does* force a fresh 2FA. ✅
6. **Linux viability**: register as an Apple *device* — no Mac at runtime. rustpush-based repos
   and pure-Rust imsg both prove this. ✅

---

## Open questions / follow-ups (not yet resolved)

- **At-rest encryption of cider's `state.plist`**: hermes-rustpush-imessage encrypts account state
  (Keychain-held random key). cider currently persists `state.plist` in a `0700` dir but does not
  encrypt it. Worth considering for parity.
- **Stable error taxonomy**: cider's `is_retryable_signin` substring-matches; hermes uses named
  categories (`apple_rate_limited`, `anisette_unavailable`, …). Aligning cider's classification
  would make the retry logic more legible.
- ~~**Anisette server pinning**~~ — **answered 2026-12-25**: cider's rotate-on-*failure* design
  is intentional and verified: rotation happens only on failed attempts (each wipe +
  re-provision genuinely mints a fresh ADI — `MD`/`MD-M` change, device-id stays stable), so a
  successful run pays exactly one 2FA for its machine identity (established fact #5), not one
  per rotation. The Rustpush-Matrix-style "which server minted the surviving ADI" marker file
  remains a nice-to-have (deep-analysis P3-12), not a correctness issue.