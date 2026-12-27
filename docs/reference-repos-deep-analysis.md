# Reference-repos deep analysis — how cider *should* work, and where it doesn't yet

*December 2026. Independent technical analysis formed by reading the six reference repos under
`~/upstream-refs/` (rustpush, apple-private-apis, imessage/Rustpush-Matrix,
hermes-rustpush-imessage, imsg, hermes-imsg-cli) and cider's own code **before** cross-referencing
this project's docs. Opinionated by design: this is a view of what correct looks like, with
evidence, not a survey.*

Repos/code read:

| Source | What I took from it |
|---|---|
| `apple-private-apis` (upstream) | GSA SRP + 2FA endpoints, `LoginState` routing, anisette providers (`omnisette`), `PersistAccountData`, newer `relog`/`CompanionDeviceInfo` |
| `rustpush` (OpenBubbles) | `OSConfig` device-identity contract, FairPlay activation, IDS CSR registration, APNs courier, keystore crate, `TokenProvider` |
| `imessage` (Rustpush-Matrix) | production persistence: keystore plist, `account_persist.rs` blob, XDG state layout, NAC validation |
| `hermes-rustpush-imessage` | encrypted at-rest state (`account-state.enc` / `aps-state.enc`), TTY credential UX, error taxonomy |
| `imsg` (+ 14-chapter cookbook) | protocol ground truth: ADI/anisette, GrandSlam, MME delegates, IDS/BAA, APNs courier, state-file discipline, throttle codes |
| `hermes-imsg-cli` | agent-gateway routing invariants (exact-chat reply, allowlists) |
| cider `src/`, `patches/`, `docs/` | the thing being analyzed |

---

## 1. How I think it should work

The architecture every reference repo converges on is the same five-layer stack. cider already
sits on this stack; the question is whether each layer is *complete*. My view, layer by layer:

### 1.1 Device identity & platform claim — "one coherent machine"

Apple's edge does a **provenance check**: the platform you claim in `X-MMe-Client-Info` must match
the environment that minted your anisette ADI. Every working repo claims a *current, plausible*
machine and never changes it mid-life:

- rustpush's `OSConfig` trait is the single decision point for "what device am I" (serial, MLB,
  UDID, product type, OS version, activation record, MME client-info blobs).
- imsg's cookbook (02-adi-and-anisette) states the rule explicitly: identity must be **plausible,
  self-consistent, and stable** — and you must never regenerate it between sign-ins, because each
  regeneration burns device-registration budget at Apple.
- Rustpush-Matrix and hermes both persist the identity and *reuse* it; hermes even refuses to
  overwrite existing encrypted state.

**My verdict:** cider's `identity.rs` + `os_config.rs` (fabricated MacBookPro identity, modern
`macOS;14.x` claim, AppleIDSettings client-info for GSA, akd service token) is the right shape and
matches all six repos. This layer needs no redesign — only protection of what it produces (see
§2.5, §4).

> **Update (2026-12-25):** implemented with one correction — the client identity is now *unified*
> on `akd` end-to-end: `MacBookPro13,3` / `Mac OS X 10.12.6 (16G29)` / `com.apple.akd` bundle +
> akd UA + akd `mme_client_info` across anisette provisioning, GSA grandslam, and the `/auth/*`
> 2FA endpoints. The previous split (AppleIDSettings for grandslam vs akd for provisioning) was
> the root cause of the systematic `-29004` "environment mismatch" refusals; unifying cleared it
> (GSA `ec: 0`, full chain verified end-to-end). See reference-repos.md established fact #6.

### 1.2 Anisette provisioning — "the machine must survive restarts"

The anisette layer (`omnisette`) is where most Linux bridges fail, because the ADI
(`state.plist` = `keychain_identifier` + `adi_pb`) *is* the machine identity. Upstream
`remote_anisette_v3.rs` shows the full lifecycle: GSA lookup → `midStartProvisioning` (spim) →
`midFinishProvisioning` (cpim → ptm/tk/rinfo), with a 60s header cache. Two invariants:

1. **Persist the ADI** across restarts, or Apple treats you as a new machine every boot (and
   re-2FA you every boot — reference-repos.md established fact #5).
2. **Record which server provisioned you.** Rustpush-Matrix writes an `anisette_server` marker
   file next to `state.plist` and keeps using that server for the identity's life; changing
   servers re-provisions and forces 2FA again.
3. **Keep the device-id stable across cache wipes.** The `keychain_identifier` seeds both
   `X-Mme-Device-Id` and `X-Apple-I-MD-LU`. Deriving it from a *stable seed* (the presented
   client identity) rather than a fresh random one means re-provisioning after a wipe still
   presents the *same* machine, so Apple's provenance check sees one coherent device instead of
   a new one every sign-in.

**My verdict:** cider persists `state_dir/anisette/state.plist` (good), derives a *stable*
device-id from the client identity so cache wipes don't look like a new machine (good), and
rotates servers on *failed* attempts (good). What's missing is the marker: on a *successful*
run, nothing records which server in the pool minted the surviving ADI, so the next restart
silently rebuilds from `servers[0]` regardless. Small, but it's exactly the kind of drift that
turns into mysterious `-29004` refusals later.

> **Update (2026-12-25):** the rotation design proved out in the field — every retry attempt
> genuinely re-provisions (fresh `MD`/`MD-M`, stable device-id), and a successful run pays
> exactly one 2FA. The predicted "mysterious `-29004`" failure mode did occur, but with a
> different root cause than drift: a *crossed* client identity between provisioning and
> sign-in (fixed by the unified `akd` claim, §1.1 update). The server-marker improvement above
> remains valid and open (P3-12).

### 1.3 Sign-in & 2FA — "one SRP login, then never again"

The GrandSlam SRP flow is universal across repos: `login_email_pass` → `Status.au ==
"secondaryAuth"` (+ `hsc: 409`) → `NeedsSMS2FA`/`NeedsDevice2FA` → trigger delivery
(`GET /auth/verify/trusteddevice`, `PUT /auth/verify/phone` with `mode:"sms"`) →
`POST /auth/verify/phone/securitycode`. The cookbook (04) adds the operational rules: throttle
codes `-22410`/`-22421` are *time-based* problems (back off, don't re-provision), while
`-22411`/`-29004` are *identity* problems (re-provision the ADI), and Apple can return
in-band errors on HTTP 200.

cider's vendored icloud-auth encodes this, with one deliberate simplification for the current
`-28248` + `noTrustedDevices: true` situation: the SMS delivery trigger fires **once**, then
hands straight to the 2FA prompt instead of pacing retries across a multi-hour window. The key
insight is that Apple validates the 6-digit code against the account's *pending challenge*, not
the client that triggered the send — so a code forced from **iCloud.com** (or any trusted device)
verifies cider's sign-in identically. The TTY prompt therefore says: if no text arrives, sign in
at appleid.apple.com, force a code send, and type that code here. The device-push trigger stays a
best-effort 5-attempt loop (≤~30s), and `sms_target()` resolves both the singular `phoneNumber`
and `trustedPhoneNumbers` shapes.

**What I think is missing at this layer:** the *exit* of the 2FA flow is not persisted. Upstream
(newer than cider's vendor base `34591f0`) added `relog()` — a password-less re-login using a
`continuation_key` (SHA-256 of the `ck` header) via `login_email_pass_inner(username,
hashed_password, is_continuation, companion)`. That is precisely the mechanism cider needs for
restarts, and cider's pinned vendor doesn't have it. See §2.4.

> **Update (2026-12-25):** implemented *without* the vendor bump — cider persists the session
> (`account.plist`: username, hashed password, `ck`/`prk`, service tokens, PET) and on boot
> **resumes** when the persisted session matches the account *and* its PET is still fresh within
> `RESUME_PET_GRACE` (30 min): `login_email_pass` is skipped entirely, so a restart needs neither
> password nor 2FA. Outside the grace window (or on any PET failure) cider falls back to a full
> re-auth, which re-provisions the machine identity via the retry loop. `relog`/`continuation_key`
> remains the cleaner long-term mechanism (P3-12 vendor refresh).

### 1.4 Session persistence — "a restart must not re-authenticate"

This is the layer where the reference repos are most unanimous, and where cider is weakest.

- **rustpush** keeps account tokens in a serializable `PersistAccountData` and the MobileMe
  delegate in a serializable `TokenProviderState`; `TokenProvider::new` takes an
  `update_state` callback so the embedder can persist on every refresh.
- **Rustpush-Matrix** (`pkg/rustpushgo/src/account_persist.rs`) stores both as one opaque blob and
  hands it back to `restore_token_provider` — its own comment says the point is "a restart reuses
  tokens that are still valid **instead of forcing an SRP login**."
- **hermes-rustpush-imessage** persists `account-state.enc` + `aps-state.enc` +
  `transport-state.enc`, encrypted, in a 0700 dir, and restores the token provider on boot.

**My verdict:** cider should do the same — persist `PersistAccountData` (from the
`update_persist` callback that `AppleAccount::new_with_anisette` already invokes), the
`TokenProviderState`, and the `APSState` (APNs token + activation keypair), then on boot call
`relog`/`restore_token_provider` and skip SRP + 2FA entirely. Only a *failed* relog should fall
back to the interactive TTY path.

**Implemented (resume fast-path):** cider realizes this without the `relog` vendor bump.
`connect` offers the persisted username as the prompt default (one Enter resumes; a different
address starts a fresh sign-in) and reuses the stored pre-hashed password without prompting.
`signin_attempt` then reloads `account.plist` and, when the session matches the account and its
PET is still usable within a generous grace window (`AppleAccount::has_resumable_pet`, since
Apple accepts recently-issued PETs well past their nominal ~5-min TTL), skips the GSA SRP + 2FA
flow entirely and goes straight to post-login (delegates → IDS → APNs). A PET aged past the grace
window falls back to the full flow, which reuses the stored username + hashed password — so only a
2FA code is re-entered, never the full credentials. See §7 (P0-2).

### 1.5 Device registration — "register once, re-register cheaply"

The IDS/APNs side (cookbook 06/07; rustpush `ids/`, `aps.rs`, `activation.rs`):

- Activation: FairPlay-signed CSR to `albert.apple.com` → device cert. The activation RSA key
  lives in the **keystore** (`RsaKey::overwrite("activation:{serial}")`).
- IDS registration: `id-register` with the NGM identity (legacy identity + `device_key` +
  `pre_key`), signed with the APNs keypair and the user's auth keypair. The NGM identity has a
  `save(tag)` path (AES-keystore-encrypted) precisely so it survives restarts.
- The keystore crate is embedder-initialized (`init_keystore`); both Rustpush-Matrix
  (`lib.rs:4128`, plist-backed `SoftwareKeystore`) and rustpush's own tests initialize it with a
  **persistent** backing store.

**My verdict:** cider's registration flow is wired correctly (`IDSNGMIdentity::new()` →
`APSConnectionResource::new` → `IMClient::new` with a persisted `ids-cache` path), but three
persistence inputs are missing: the keystore itself, the NGM identity, and the APS state. See §4.

### 1.6 Daemon operating state — "unattended means unattended"

A bridge for a 20-person group chat runs under systemd for weeks. The operating invariants every
reference repo respects:

- Credentials only at a TTY with echo off (hermes `getpass`; cider `read_tty_secret` via `stty`) —
  cider matches. ✅
- **Non-interactive restart**: after the first login, boot must complete with *zero* prompts.
  Rustpush-Matrix and hermes both achieve this via persisted tokens; cider does not (§2.4).
- Stable message-routing identity: hermes-imsg-cli's core invariant is that a reply returns to
  the **exact** conversation that produced the inbound — never re-derived. cider's integer
  `chat_id` must therefore be stable across restarts, not arrival-order (§2.6).
- Rate-limit categories are *expected and recoverable*: hermes ships a named taxonomy
  (`apple_rate_limited`, `anisette_unavailable`, `ids_rejected`, `imessage_disabled`,
  `missing_pet`, `bad_credentials`, `verification_failed`, `network_or_apple_service`). Substring
  matching works but is brittle; a named enum is what I'd want in a daemon that must classify
  hundreds of failures unattended.

### 1.7 Webhook / agent contract — "the bridge is policy-free, but not loss-free"

cider's contract (POST inbound JSON → `{"text": ...}` back) matches hermes-imsg-cli's
agent-gateway philosophy: one integration point, agent-agnostic, bridge holds no model policy.
That's right. But a *loss-aware* transport (hermes-rustpush-imessage's own words: "loss-aware
local transport state") also guarantees:

- every inbound is either forwarded or explicitly dropped-with-reason;
- replies are ordered per chat (a group conversation interleaved out of order reads as
  nonsense);
- a failing agent doesn't silently swallow messages (retry, or dead-letter with a log line).

cider spawns a task per message (good — a slow agent can't block the pump), but has no per-chat
ordering, no retry/dead-letter, and no dedup of APNs redeliveries. See §2.6/§4.

---

## 2. What cider may have missed

Ranked by severity. Evidence is file:line in cider or the reference repos.

### P0-1 — The keystore is never initialized: first successful sign-in will panic

> **Status (2026-12-25): implemented** — `src/keystore.rs` initializes a plist-backed
> `SoftwareKeystore` (`keystore.plist`, 0600) in `cmd_run()` *before* `transport.connect()`.
> Verified: albert activation + IDS registration ran on the persisted key material.

`keystore()` is `KEYSTORE.get().expect("GLOBAL not initialized")`
(`vendor/rustpush/keystore/src/lib.rs:67-75`). Several places on cider's exact run path call it:

- `APSConnectionResource::do_connect` → `activate()` (`vendor/rustpush/src/aps.rs:1424-1430`) →
  `RsaKey::overwrite("activation:{serial}", 1024, …)` (`activation.rs:68`);
- IDS identity storage → `AesKeystoreKey::ensure("ids:identity-storage-key:{tag}", 256, …)`
  (`ids/user.rs:430,441`);
- the APS keypair itself is `KeyPairNew<RsaKey>` (`aps.rs:1182`).

cider's `src/` never calls `init_keystore` (grep: zero hits in `src/`, `patches/`, `Cargo.toml`).
Both Rustpush-Matrix (`pkg/rustpushgo/src/lib.rs:4128`) and rustpush's own tests initialize a
`SoftwareKeystore` with a persistent backing store before touching any of this. **As things
stand, the first run that survives `-28248` and reaches APNs activation will panic** — which is
exactly the run nobody has had yet, so this is a latent, not observed, bug. Fix: initialize a
plist-backed `SoftwareKeystore` under `CIDER_STATE_DIR` (0600) in `cmd_run()` *before*
`transport.connect()`, mirroring `account_persist`/`resolve_xdg_data_dir` in Rustpush-Matrix.

### P0-2 — No session persistence: every restart is a full SRP login + TTY 2FA prompt

> **Status (2026-12-25): implemented** — session persisted to `account.plist` (0600) via a real
> `update_persist` closure; boot **resumes** (no SRP, no 2FA) when the session matches and the
> PET is within `RESUME_PET_GRACE` (30 min), else re-auths. TTY path is first-run/fallback only
> (resume-without-relog; see §1.3 update).

`rustpush::AppleAccount::login` (the static convenience constructor in the vendored
icloud-auth `client.rs`, ~line 366) builds the account with
`AppleAccount::new_with_anisette(client_info, anisette, None, Box::new(|_| {}))` —
`persisted = None` and a **no-op** `update_persist` callback. So the `PersistAccountData`
(username, hashed password, `ck`/`prk`, service tokens) produced by a successful login is
**discarded when the process exits**. Consequences:

- every restart re-runs GrandSlam SRP and re-prompts for the 2FA code at `/dev/tty`;
- the documented systemd unit (`setup-guide.md`: `Type=simple`, no TTY allocation,
  `Restart=on-failure`) will then **crash-loop or hang** on `read_tty_line` — there is no
  controlling terminal under a default service;
- the module doc in `transport.rs:17-18` ("State (tokens, IDS identity, activation) is persisted
  … later runs reload and re-register") describes an intent that the code does not implement.

Fix (the big one): construct the account via `AppleAccount::new_with_anisette` directly with a
real `update_persist` closure that writes `PersistAccountData` to `state_dir` (0600), create a
`TokenProvider` and persist its `TokenProviderState` the way hermes does
(`sidecar/runtime.py:400-406`: `persist_blob` + `mme_delegate_json`), and on boot restore them —
preferably via upstream's `relog`/continuation path (§1.3) so a restart needs *no password and no
2FA*. Keep the TTY path strictly as the first-run/fallback. This also makes the systemd unit
honest.

### P0-3 — `chat_id` is not stable across restarts, breaking the webhook contract

> **Status (2026-12-25): implemented** — `ChatRegistry` is durable (`chats.json` under the state
> dir): chat keys → ids survive restarts, so agents can key per-chat state safely.

`ChatRegistry` (`transport.rs:73-105`) is an in-memory `HashMap` with `next_id` starting at 1,
assigned **in arrival order**. The agent contract (`agent-integration.md`) shows
`"chat_id": 42` as if it were a durable identifier — but after a restart, ids are reassigned by
whatever message arrives first. Any agent that persists per-chat history, allowlists, or routing
state keyed by `chat_id` (the entire point of a stable id) gets corrupted on every restart.
Compounding it: `chat_key` prefers the group *name* (`transport.rs:109-122`), so renaming the
group orphans the old id and mints a new one mid-life.

Fix: either (a) persist the registry (`chat-key → chat_id`) under `state_dir` and load it on boot,
or (b) derive `chat_id` deterministically from the stable key (e.g. first 8 bytes of
SHA-256(chat_key) → i64). I'd do (b) *plus* (a) for the human-friendly mapping — and key groups by
participant set rather than name, using the name only as a display field. `InboundMessage`
already carries `chat_identifier`; make it the durable key.

### P1-4 — Fresh IDS identity every run: burning registration budget

> **Status (2026-12-25): implemented** — `IDSNGMIdentity` persisted (`ids-identity.bin`) and
> restored on boot; a fresh identity is minted only when no saved one loads.

`transport.rs:425` calls `IDSNGMIdentity::new()` — inside the post-login retry loop, no less —
which generates brand-new `device_key`/`pre_key`/legacy identity keys **every attempt and every
restart**. Apple never sees the same device identity twice, so every run is a fresh `id-register`:
this burns the per-serial IDS registration budget (imsg's golden rules: ~10 registrations per
serial), churns the APNs token, and orphans the key-agreement state tied to the old identity
(group-chat NGM keys won't match). The `ids-cache` `KeyCache` (`IMClient::new` cache_path,
`transport.rs:437`) persists *registration/handle* state but not the NGM identity itself.

Fix: persist the `IDSNGMIdentity` (its `save(tag)`/AES-keystore path exists for exactly this) and
restore it on boot via `IDSNGMIdentity::new_with_legacy` + saved device/pre keys; only mint a new
identity when the hardware identity actually changes.

### P1-5 — `APSState` not persisted: re-activation on every restart

> **Status (2026-12-25): implemented** — `APSState` (token + activation keypair) persisted
> (`aps-state.plist`) and passed into `APSConnectionResource::new`; restarts reuse the activated
> state instead of re-activating at albert.

`transport.rs:428` passes `None` to `APSConnectionResource::new(config, state)`, so the APNs
token and the FairPlay activation keypair are regenerated every run → a fresh Albert activation
each boot. hermes persists `aps-state.enc` and feeds it back (`runtime.py:262-263`);
Rustpush-Matrix persists the activation key in its keystore plist. Fix: serialize
`APSState { token, keypair }` (the keypair lives in the keystore once P0-1 is fixed) under
`state_dir` and pass it in — this is what makes "later runs reload and re-register" true.

### P1-6 — No `TokenProvider`: MME delegate tokens are never refreshed

> **Status (2026-12-25): not yet addressed** — no `TokenProvider` is constructed; delegate
> tokens are still re-fetched each boot (which masks expiry within a run). Still worth doing for
> a long-lived daemon.

cider never constructs a rustpush `TokenProvider` (the thing that owns `refresh_mme` and the
serializable `TokenProviderState`). The post-login loop re-fetches delegates each boot, which
masks this *within* a run, but a daemon that stays connected for weeks will hold expiring
delegate tokens with no refresh path. Both Rustpush-Matrix and hermes create and persist one.
Fix: create the `TokenProvider` alongside the account in `connect()`, persist its state with the
same 0600 discipline, and restore on boot.

### P1-7 — IDS 6005 is retried as "transient" instead of forcing re-auth

`identity_manager.rs` `generate()` treats `IDSError(6005)` as `needs_relog`
(`AuthInvalid`/`RegisterFailed` → the resource re-authenticates). cider's post-login retry loop
(`transport.rs:395-462`) retries the *whole sequence with the same account object* on any error —
including 6005, where the account's auth token is invalid and the retries will keep failing until
all 15 attempts are exhausted, at which point the outer connector loop (`main.rs:148-161`) falls
back to a **full re-sign-in + TTY prompt** (again: broken under systemd). Fix: classify 6005
(hermes calls it `ids_rejected`) as "re-authenticate/relog", not "retry post-login with the same
tokens".

### P2-8 — Webhook failures silently drop messages; no ordering, no dedup

`agent.rs:69-75` returns `None` on any transport error, and `main.rs:186-191`'s
`if let Some(reply)` then drops the message with no retry, no dead-letter, and no
forward-compatibility log beyond the webhook error line. Also: one task per message means replies
within a single chat can interleave/out of order (bad for a 20-person group), and APNs
redeliveries (reconnect windows) are not deduped by `guid`. Fix: per-`chat_id` serialized
delivery (a small task queue keyed by chat), bounded retry with backoff on agent failure (then
log-and-drop), and a seen-`guid` set (hermes keeps `MAX_SEEN_KEYS = 16_384` for exactly this).

### P2-9 — `is_from_me` is hardcoded false: the skip-filter is dead code

`to_inbound` (`transport.rs`, ~line 585) always sets `is_from_me: false`, so
`should_forward`'s `cfg.skip_from_me` check (`main.rs:204`) can never fire. If the bot's own
sent messages echo back over APNs (they can — the device is registered), the agent will see the
bot talking to itself and may reply to its own message → loop risk in a busy group. Fix
(implemented): flag from-me from the message's own metadata (compare `inst.sender` against
`my_handles`), and drop own-message echoes unconditionally in `should_forward` — not a
config knob.

### P2-10 — Retryable-error list misses the documented GSA throttle family

`is_retryable_signin` (`transport.rs:194-221`) covers `-29004`/`-80044`/`-80045` (identity
refusals), network, anisette, 2FA-delivery, and plist-parse — but not the cookbook's throttle
codes: `-22410` (rate limit), `-22421` (account/IP throttle), `-22411` (stale anisette →
re-provision). These are *retryable-after-backoff* (and for `-22411`, re-provision) families;
today they fall through to "give up" or get caught incidentally by the parse catch-all. Also,
substring matching ("timeout", "rate") is brittle — hermes' named categories are the model to
copy: an enum (`RateLimited`, `VerificationFailed`, `AnisetteUnavailable`, `IdsRejected`, …)
driving the retry policy, with the codes as data.

### P2-11 — `noTrustedDevices` should short-circuit the device trigger

For the current account state (`noTrustedDevices: true`), `send_2fa_to_devices()`
(`GET /auth/verify/trusteddevice`) is a guaranteed-waste call on every sign-in attempt. The
vendored client already treats delivery triggers as best-effort; make it smarter: when
`get_auth_extras` reports `noTrustedDevices`, skip the device trigger and go straight to SMS —
and if *multiple* trusted numbers exist, let the TTY user pick the target instead of
`sms_target()` guessing one.

### P3-12 — Minor but worth doing

- **Anisette server marker**: record which pool server provisioned the surviving ADI
  (Rustpush-Matrix's `anisette_server` file) so restarts don't silently re-provision from
  `servers[0]`.
- **`generate_validation_data` is raw UDID bytes** (`os_config.rs`): plausible, but the real
  NAC/Absinthe qualify blob (imsg doc 03; Rustpush-Matrix's `nac-validation/`) is richer. Fine
  for now; flag as the first thing to revisit if Apple starts rejecting `X-Mme-Nas-Qualify`.
- **At-rest encryption**: `state.plist` holds `hashed_password` + `ck`/`prk` + tokens at 0600
  but unencrypted. hermes encrypts (Keychain-held key). On Linux, an optional
  `CIDER_STATE_KEY` (age/secrecy) or keyring integration, default-off so unattended boots keep
  working, would close the gap without breaking the single-binary constraint.
- **Vendor refresh**: cider's icloud-auth base (`34591f0`) predates `relog`,
  `CompanionDeviceInfo`, `continuation_key`/`password_reset_key`, and `login_email_pass_inner`.
  Bumping the pin and adopting `relog` is what makes P0-2 clean.
- **systemd unit**: after P0-2, add `TTYPath=`/`StandardInput=tty` *or* document that only the
  first run is interactive; also note the double-retry (unit `RestartSec=5` + the internal
  connector loop) is harmless but noisy.

---

## 3. What cider already gets right (validated against the refs)

Worth pinning so future sessions don't "fix" these:

1. **TTY-only credentials with echo off** (`read_tty_secret` via `stty`) — identical principle to
   hermes' `getpass` setup; never env/argv. ✅
2. **Best-effort 2FA delivery triggers that never block the prompt** — matches hermes'
   "rate-limiting is expected and recoverable" philosophy and the cookbook's throttle guidance;
   the SMS trigger fires once and falls through to the TTY prompt regardless of `-28248`, with
   the prompt telling the user to force a send from iCloud.com if no text lands (the code is
   validated against the account's pending challenge, not the triggering client). ✅
3. **Anisette state persistence + server rotation on machine-identity refusal** — same recovery
   strategy Rustpush-Matrix uses (wipe ADI → re-provision → fresh 2FA), with the addition of
   rotating *which server* mints the machine, which is arguably better than the refs. ✅
4. **Platform claim matched to the anisette server's declared environment** — exactly the GSA
   provenance requirement (imsg doc 02/04). Now unified end-to-end on `akd` (`MacBookPro13,3` /
   `Mac OS X 10.12.6` / `com.apple.akd`) across provisioning, grandslam, and the `/auth/*` 2FA
   endpoints — verified against the pool servers' `/v3/client_info`. ✅ (The earlier split
   AppleIDSettings/akd claim was the `-29004` root cause; see §1.1 update.)
5. **Fabricated-but-stable hardware identity** (`init` → reuse, never regenerate between
   sign-ins) — the imsg cookbook's three rules (plausible / self-consistent / stable) encoded in
   one file. ✅
6. **Agent-agnostic webhook contract** with per-chat filtering (`CIDER_CHAT_FILTER`,
   `CIDER_GROUP_ONLY`) — mirrors hermes-imsg-cli's routing-invariant approach without importing
   its macOS assumptions. ✅
7. **0700 state dir, `ids-cache` KeyCache persisted, dedicated Apple ID** — all consistent with
   the refs' state discipline. ✅
8. **Retry loops that don't re-consume 2FA codes** (post-login sequence retried with the *same*
   logged-in account; `login_apple_delegates` patched with 5-attempt terms acceptance) — the
   rustpush.patch changes are well-aimed at the "Apple 5xx / HTML error page" failure mode. ✅

---

## 4. Prioritized suggestions (concrete)

> **Status (2026-12-25):** items 1–4 are implemented (see the per-item status markers in §2).
> Items 5+ remain open suggestions.

Ordered by (impact × urgency), each with the smallest change that captures most of the value:

1. **Initialize a persistent keystore** — in `cmd_run()`, before `transport.connect()`:
   `init_keystore(SoftwareKeystore { state: <loaded or default>, update_state: <write plist to
   state_dir/keystore.plist>, encryptor: NoEncryptor })`, mirroring
   `pkg/rustpushgo/src/lib.rs:4128`. *Without this, the first run past 2FA panics.*
2. **Persist and restore the session** — build the account with
   `AppleAccount::new_with_anisette(..., persisted: Some(load(state_dir/account.json)),
   update_persist: save(state_dir/account.json))`; add a `TokenProvider` + persisted
   `TokenProviderState`; on boot, `relog` (after vendor bump) or `restore_token_provider` instead
   of SRP+2FA. TTY prompts become first-run-only. *This is the difference between a daemon and a
   script.*
3. **Make `chat_id` durable** — persist `ChatRegistry` (or derive ids deterministically from the
   chat key); key groups by participant set, not name. *Protects every agent that stores
   per-chat state.*
4. **Persist the device registration inputs** — `IDSNGMIdentity` (via its save/restore path) and
   `APSState` (token + activation keypair) under `state_dir`; pass the loaded `APSState` into
   `APSConnectionResource::new`. *Stops burning per-serial registration budget and Albert
   activations on every restart.*
5. **Classify 6005 as re-auth, not transient retry** — in the post-login loop, on
   `IDSError(6005)` break out to a fresh sign-in (or `relog`) instead of retrying with stale
   tokens. *Prevents the 15-attempt waste + TTY-prompt fallback.*
6. **Harden the webhook path** — per-chat serialized delivery, bounded retry on agent failure,
   seen-`guid` dedup, and a real `is_from_me` (fix the hardcoded false). *Makes the bridge
   loss-aware like the refs' transports.*
7. **Replace substring error matching with a named taxonomy** — enum categories
   (`RateLimited`, `IdentityRefusal`, `AnisetteUnavailable`, `IdsRejected`, `BadCredentials`,
   `VerificationFailed`, `NetworkOrAppleService`) with the GSA codes (`-22410`, `-22421`,
   `-22411`, `-29004`, `-80044`, `-80045`, `-28248`) as data. *Legibility for unattended
   operation; hermes' taxonomy is the template.*
8. **Short-circuit 2FA for `noTrustedDevices`** — skip `GET /auth/verify/trusteddevice`, go
   straight to SMS; offer number selection when `get_auth_extras` lists several. *Fewer wasted
   calls, faster first login under the current quota.*
9. **Record the provisioning anisette server** next to `state.plist` (marker file) and reuse it
   on restart. *Prevents silent re-provisioning drift.*
10. **Optional at-rest encryption + vendor bump** — `CIDER_STATE_KEY` (age/secrecy) or keyring,
    default-off; bump the icloud-auth pin to pick up `relog`/`CompanionDeviceInfo`. *Closes the
    hermes-parity gap without breaking the single-binary, no-SaaS constraint.*

---

## 5. Cross-reference with the existing docs

- **`findings.md`** — strategy (option D: Linux-native rustpush wrapper) holds up; nothing to
  correct. Its "fabricate IDs → Apple doesn't strictly validate" claim is right but incomplete:
  the *stable* part matters as much as the plausible part (see §1.1).
- **`reference-repos.md`** — the six "established facts" all survive contact with the code. Its
  three open questions (at-rest encryption, error taxonomy, anisette pinning) are real but
  **incomplete**: they miss the keystore init (P0-1), session persistence (P0-2), `chat_id`
  durability (P0-3), NGM identity + APS state (P1-4/5), and the 6005 classification (P1-7). Fold
  those in.
- **`architecture.md`** — the data-flow diagram is accurate; the claim that cider "wraps rustpush
  (APNs / IDS / iMessage)" is right, but the doc should state the persistence contract explicitly
  (what lives in `CIDER_STATE_DIR`: anisette ADI, account tokens, token-provider state, IDS
  identity, APS state, keystore, chat registry) — today that contract only exists in a
  `transport.rs` comment that the code doesn't yet honor.
- **`setup-guide.md`** — the systemd unit is the one place the docs and code *contradict*: a
  `Type=simple` service with `Restart=on-failure` cannot satisfy cider's current TTY-first design
  (P0-2). After the session-persistence fix, the unit becomes correct as-is; until then it should
  carry `StandardInput=tty` or a note. The old `CIDER_ANISETTE_URL` vs
  `SidecarConfig.anisette_servers` naming question is now moot — anisette is minted
  in-process (ClearADI), so there is no anisette URL config at all.
- **`bridge-guide.md` / `agent-integration.md`** — the webhook contract is sound; add the
  durability caveat for `chat_id` (P0-3) and the loss-awareness guarantees (P2-8) once
  implemented, so agent authors know what they can rely on.

---

## 6. Bottom line

cider's *shape* is right — it independently converged on the same five-layer stack (fabricated
stable identity → remote anisette → GSA SRP + SMS 2FA → IDS/APNs registration → agent webhook)
that all six reference repos use, and several of its choices (server rotation on identity
refusal, best-effort 2FA triggers, TTY-only credentials) are at or above ref parity.

What separates it from the production-grade refs is **persistence discipline**: the keystore is
never initialized (a latent panic on the first successful sign-in), the session/identity/APS
state that every ref persists is discarded on exit, and the `chat_id` the webhook contract
promises is not durable. Fix P0-1 through P0-3 and cider stops being a script that happens to run
as a daemon and starts being one.

---

## 7. Implementation status (Dec 24, 2026)

The P0s — plus the cheap, high-value P1/P2 items — are **implemented** on
`fix/apple-signin-identity-rotation` (branch kept; main untouched), with tests:

| Item | Status | Where |
|---|---|---|
| **P0-1 keystore init** | ✅ done | new `src/keystore.rs` (plist-backed `SoftwareKeystore` under `CIDER_STATE_DIR`, loaded-then-saved so keys stay stable); called in `cmd_run` **before** any rustpush key op. `keystore` added as a direct dep (`vendor/rustpush/keystore`). Test: `keystore_init_supports_key_operations`. |
| **P0-2 session persistence** | ✅ done | `signin_attempt` in `transport.rs` builds via `AppleAccount::new_with_anisette(..., persisted: Some(load(account.plist)), update_persist: save(account.plist))` and drives the GSA login + 2FA state machine itself (same states as `login_with_anisette`, best-effort triggers preserved). Session material (tokens/spd/dsid/adsid) now persists in `account.plist` (0600) instead of being discarded. **Resume fast-path (implemented):** `connect` reuses the persisted credentials (username offered as the prompt default, stored pre-hashed password reused without prompting), and `signin_attempt` skips the GSA SRP + 2FA flow entirely when the reloaded session matches the account and its PET is still usable within `RESUME_PET_GRACE` (6 h; `AppleAccount::has_resumable_pet`, gated by the pure `persisted_session_resumable` predicate) — straight to post-login, so a restart reuses the session instead of re-prompting. A PET aged past the grace window falls back to the full flow, which reuses the stored username + hashed password (only a 2FA code is re-entered). Tests: `resume_gate_requires_matching_account_and_valid_pet`, `persisted_account_session_roundtrips`. |
| **P0-3 durable `chat_id`** | ✅ done | `ChatRegistry::persistent(chats.json)` — reloads on boot, saves on every change; `chat_key` now keys groups by **sorted participant set** (immutable) instead of name, so renames don't orphan ids; existing entries refresh display metadata without moving the id. Test: `chat_ids_persist_across_restarts`. |
| **P1-4 persistent IDS identity** | ✅ done | `ids-identity.bin` via `IDSNGMIdentity::save/restore("cider")` (keystore-encrypted); restarts reuse the device identity instead of burning the per-serial registration budget. |
| **P1-5 persistent `APSState`** | ✅ done | `aps-state.plist` — activated APNs token + FairPlay keypair saved after `APSConnectionResource::new`, reloaded on boot → restarts skip re-activation. |
| **P2-6 webhook robustness** | ✅ partial | guid **dedup** added in the forwarder (APNs redelivery no longer double-posts); `is_from_me` now derived from sender-vs-bot-handles, so `CIDER_SKIP_FROM_ME` is live. *Still open:* retry/dead-letter on agent failure, per-chat ordering. |
| **P2-7/8/9/10** | ⏳ open | error taxonomy, `noTrustedDevices` short-circuit, GSA throttle family in `is_retryable_signin` — not yet done (next pass). |

Vendor deltas (round-trip verified): `patches/apple-private-apis.patch` (against pristine
`b8598d2`) adds the `VerifyBody::sms(phone_id)` constructor, `Clone` on
`PersistAccountData`/`FetchedToken`, and `AppleAccount::has_resumable_pet(grace)` (the resume-gate
PET check, with a caller-supplied grace window); `patches/rustpush.patch` (against rustpush HEAD, `src/` only) adds the
`login_apple_delegates` retry loop plus a `Connection: close` header — a fresh TCP connection per
delegate attempt, cheap insurance against the auth edge misbehaving on keep-alive reuse.