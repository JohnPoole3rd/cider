# 409 `ICLOUD_UNSUPPORTED_DEVICE` on the setup.icloud.com delegate step — root-cause research & fix plan

> **Status (2026-12-25): implemented & verified** — fixed by porting upstream `open-absinthe`
> NAC emulation into cider (`IMDAppleServices` fetched once + cached under `CIDER_STATE_DIR`,
> TLS via rustls/ring); the delegate/accept-terms step now returns 200, and the full sign-in
> chain was verified end-to-end.

Date: 2026-12-24 · Scope: deterministic `409 Conflict` (`application/xml` plist body) from
`login_apple_delegates` → accept-terms on `https://setup.icloud.com/setup/signin/v2/login`, with
`localizedError = ICLOUD_UNSUPPORTED_DEVICE` and description
**"Cannot create another iCloud account with this device"**. The GSA sign-in (SRP + 2FA) leg
succeeds; the 409 is exclusively in the post-login delegate/accept-terms step and reproduces
15/15 attempts over ~15 minutes, so it is a real device/account-association rejection, not
transient.

## 0. TL;DR

The 503 fix got us to Apple's application layer. The 409 is a **device-provenance rejection**,
not an auth failure. Three things are wrong with how cider presents the device on the v2 delegate
call, in descending order of likelihood:

1. **`X-Mme-Nas-Qualify` is not a NAC/Absinthe attestation blob.** cider base64-encodes the *raw
   UDID string bytes* (36 bytes → 48 b64 chars). MME v2 expects a **fresh, signed NAC validation
   blob** — 597 bytes (v7) / 796 b64 chars — built from the machine identifiers and embedding the
   exact `X-MMe-Client-Info` string. This is the primary cause.
2. **Two unrelated device identities are presented.** The anisette `X-Mme-Device-Id`
   (`b1672251-c6b9-8178-54ee-3c8ffcc865c3`, derived by SHA-256 of the *client-identity strings*)
   has no relationship to the hardware UDID (`70A724F7-…`) that NAS-qualify, activation, and
   `get_device_uuid` use. A proper NAC blob embeds the hardware UUID, so the anisette device-id
   must be made consistent with it.
3. **The macOS hardware headers are missing from the delegate request** (`X-Apple-I-SRL-NO`,
   `X-Apple-I-MLB`, `X-Apple-I-ROM`). A real Mac sends these; their absence makes the "hardware
   session" incomplete.

Fixing (1) alone will most likely clear the 409; (2) and (3) are needed for the device record to
be *coherent* (and to avoid the follow-on `ICLOUD_INVALID_DEVICE_TOKEN` / IDS Error-6001 class).

---

## 1. What the logs actually show

From `/tmp/opencode/cider-run.log` (current run, RUST_LOG=debug):

- The delegate POST connects to `setup.icloud.com` (17.248.x.x), ALPN negotiates `h2`, the request
  flushes (~2.6 KB), and the app layer replies **`409 Conflict`,
  `content_type=Some("application/xml; charset=UTF-8")`** — every single attempt, 15/15
  post-login attempts, ~15 minutes apart in aggregate.
- The parsed plist carries `localizedError = ICLOUD_UNSUPPORTED_DEVICE`, `description =
  "Cannot create another iCloud account with this device"`, plus the v2 dialog fields
  (`protocolVersion 2`, `ErrorID`, `Header`, `Body`, `DialogType`). This is an **application-layer
  plist verdict**, not an edge/HTML rejection (which is what the 503 was).
- The immediately preceding legs in the same run are healthy: `request_update_account`
  (`setup.icloud.com/setup/update_account_ui`) returns 200, and the GSA SRP + 2FA sign-in
  succeeded (resume fast-path reuses the PET). So the account and the network path are fine; the
  rejection is specifically about the **device** presented to the delegate endpoint.

The exact error text matches Apple's stock MME setup-service verdict for an unsupported/mismatched
device. Public corroboration of the same string:

- tonymacx86 (Hackintosh): *"iCloud returns `ICLOUD_UNSUPPORTED_DEVICE` … More detailed error says
  'Cannot create another iCloud account with this device' … all these errors are related to
  Hardware changes to the Mac. Substantially, my **Hardware UUID is changed**!"* — i.e. the device
  identity Apple sees is inconsistent/unsupported.
- The open-madrid protocol spec (rev 26) records the **same live verdict** on this exact endpoint
  and root-caused it to the **validation-stamp (NAC blob)**: *"HTTP 409
  `ErrorID=ICLOUD_UNSUPPORTED_DEVICE` … root cause (rev 26) was the validation-stamp replay
  guard; after the stamp fix the chain completed."*

## 2. The device-identity surface cider presents today (verified against code + a recomputation)

| Surface | Value / shape | Where it comes from |
|---|---|---|
| Hardware identity | `MacBookPro16,3`, serial `G6LCDQH8TEVA`, MLB `G6L960141DZ0S76RP`, UDID `70A724F7-9B0E-4AD5-A45C-2121CFD913DD`, board `Mac-5F9802EFE386AA28` | `hardware-identity.json` → `HardwareIdentity` |
| Anisette `X-Mme-Device-Id` | `b1672251-c6b9-8178-54ee-3c8ffcc865c3` | `omnisette::identity_seed()` = SHA-256 of the 6 client-identity strings → first 16 bytes → `AnisetteState::with_seed` → `device_id()` = `Uuid::from_bytes(keychain_identifier)` |
| `X-Mme-Nas-Qualify` | `NzBBNzI0RjctOUIwRS00QUQ1LUE0NUMtMjEyMUNGRDkxM0RE` (48 b64 chars) | `os_config::generate_validation_data()` returns `self.identity.udid.as_bytes()` (the **raw ASCII UDID string**, 36 bytes), base64'd in `login_apple_delegates` |
| Delegate request headers | anisette set + `X-Mme-Client-Info` + `X-Mme-Nas-Qualify` + `X-Apple-ADSID` + `X-Apple-Frame-Id` + Basic auth | `vendor/rustpush/src/auth.rs::login_apple_delegates` |
| **Missing** hardware headers | `X-Apple-I-SRL-NO`, `X-Apple-I-MLB`, `X-Apple-I-ROM` | not sent on the delegate call |

Recomputed to confirm (matches the live values): SHA-256 of the NUL-joined client-identity strings
→ `b1672251-c6b9-8178-54ee-3c8ffcc865c3`; base64 of the raw UDID string → the 48-char
`NzBBNzI0…` blob above.

**The inconsistency, stated plainly:** the anisette layer tells Apple the device is
`b1672251-…` (a UUID minted from the *app/bundle/platform strings*), while NAS-qualify and the rest
of the identity surface tell Apple the device is `70A724F7-…` (the fabricated hardware UDID). These
are two different machines as far as Apple's setup service is concerned — and the NAS-qualify
payload is not a valid attestation of *either*.

## 3. Ranked root-cause hypotheses

### H1 (most likely): `X-Mme-Nas-Qualify` is not a NAC/Absinthe attestation blob

**Evidence.**
- imsg cookbook `03-nac-absinthe.md`: NAC/Absinthe is "Apple's software DRM attestation stamp. It
  gates both `X-Mme-Nas-Qualify` (MME delegate login) and `validation-data` (`id-register`)." For
  **MME v2 (`POST /setup/signin/v2/login`)** the stamp must be the **native v7 layout — 597 bytes /
  796 base64 chars** — and *"Apple compares the `X-MMe-Client-Info` string inside the v7 stamp
  against the HTTP header and Anisette identity. A mismatch returns `ICLOUD_UNSUPPORTED_DEVICE`."*
- imsg cookbook `05-mme-delegates-and-tokens.md`: for v2, the NAC stamp is **required** (597 B v7
  matching `X-Mme-Client-Info`); *"On MME v2, Apple rejects a mismatched hardware session or
  `X-Mme-Client-Info` string with `ICLOUD_UNSUPPORTED_DEVICE`."*
- open-madrid spec §1.1/§1.5: the validation blob is *"built from machine identifiers: serial
  number, board ID, model, disk UUID"*, *"valid 15 minutes after generation"*, submitted *"base64,
  as the `X-Mme-Nas-Qualify` header of the iCloud login"*, and is **replay-guarded** (one mint =
  one device record; a reused/consumed blob answers 409).
- cider sends `base64(raw UDID string)` = **48 chars**, which is ~1/16th of a real v7 blob and
  carries none of the required structure (no hardware block, no embedded client-info, no
  attestation/signature). Apple's setup service cannot validate it as a device stamp, so it answers
  `ICLOUD_UNSUPPORTED_DEVICE`.

This is the single most likely cause and the one the public RE records pin as the 409 trigger on
this endpoint.

### H2 (likely contributing): anisette device-id is unrelated to the hardware UDID

**Evidence.**
- Rustpush-Matrix (jasonlaguidice/imessage) DeepWiki: *"LocalMacOSConfig … ensures the `device_id`
  always matches the hardware `platform_uuid`. This is critical because the Network Access Control
  (NAC) validation data embeds the hardware UUID, and a mismatch results in Apple Error 6001."*
- imsg cookbook `02-adi-and-anisette.md`: `unique_device_id` → `X-Mme-Device-Id` (uppercase UUID
  v4), generated **once per installation** and kept unchanged; the NAC hardware block carries the
  platform UUID.
- cider's `identity_seed()` derives the anisette device-id from `ak_context_type` /
  `client_app_name` / `client_bundle_id` / the three MME client-info blobs — **none of which carry
  the hardware UDID, serial, or MLB**. So the anisette machine (`b1672251-…`) and the hardware
  identity (`70A724F7-…`) are decoupled. Even with a correct NAC blob (H1), the blob would embed
  `70A724F7-…` as the platform UUID while the anisette headers say `b1672251-…` — a provenance
  mismatch of exactly the kind Apple rejects.
- Related gap: `os_config::get_private_data()` omits the device UUID entirely (the rustpush
  `macos.rs` reference includes `u = device_id.to_uppercase()`); the IDS registration private data
  should carry it too.

### H3 (likely contributing): macOS hardware headers missing from the delegate request

**Evidence.**
- open-madrid spec §1.1: the macOS anisette/hardware header set includes
  `X-Apple-I-MLB`, `X-Apple-I-ROM` (lowercase hex), `X-Apple-I-SRL-NO`.
- imsg cookbook `05` v2 request sketch includes `X-Apple-I-SRL-NO: {serial_number}`.
- cider's delegate request (`login_apple_delegates`) sends the anisette set + client-info +
  NAS-qualify + ADSID + Frame-Id, but **no** `X-Apple-I-SRL-NO` / `X-Apple-I-MLB` /
  `X-Apple-I-ROM`. Note `login_client_info()` sets `hardware_headers: HashMap::new()`, and even a
  populated `hardware_headers` map only rides the *provisioning* requests
  (`omnisette::build_apple_request`), **not** the `get_headers()` base set that the delegate call
  uses — so these must be added explicitly on the delegate request.
- The imsg cookbook's "mismatched hardware session" warning covers this: an incomplete hardware
  header set is part of what makes the session look unsupported.

### H4 (less likely): device-id "pollution" by prior sign-ins

The task's alternative hypothesis — that the device-id is polluted by repeated test sign-ins — is
**not** the primary driver here: cider's anisette device-id is *stable* across wipes (via
`with_seed`), and the verdict string is about device *support* (`ICLOUD_UNSUPPORTED_DEVICE`), not
account/device pollution. The open-madrid replay-guard 409 is about a **reused NAC blob**, not a
reused device-id. Pollution would matter *after* H1–H3 are fixed (e.g. if many inconsistent device
records accumulated for the account), so keep the identity stable and deregister cleanly, but don't
chase it first.

## 4. Concrete recommendations (ranked by likelihood of fixing the 409)

### R1 — Mint a real NAC/Absinthe validation blob for `X-Mme-Nas-Qualify` (fixes H1) — **do this first**

**File:** `src/os_config.rs` · **Function:** `generate_validation_data()`

Replace `Ok(self.identity.udid.as_bytes().to_vec())` with a genuine NAC attestation blob. The
three-step handshake (imsg `03-nac-absinthe.md`, open-madrid §1.1):

1. **Fetch the cert chain:** `GET http://static.ess.apple.com/identity/validation/cert-1.0.plist`
   → parse `cert` (~2385 B concatenated DER); take the second cert (`DRM Technologies A01`) RSA
   modulus/exponent.
2. **Build the 338-byte `session-info-request`** (`NACInit`): 5 random u32 words → 256-byte
   RSA-2048 plaintext block → `rsa_ct = pow(plaintext, 65537, N)`; prepend the 72-byte
   authenticated trailer. POST it as `{"session-info-request": <data>}` to
   `https://identity.ess.apple.com/WebObjects/TDIdentityService.woa/wa/initializeValidation`
   → 698-byte `session-info`.
3. **Sign** (`NACSign`) into the **v7 (597 B)** layout for MME v2, embedding the hardware block
   (product name, serial, platform UUID = `udid`, root-disk UUID, board-id, OS build, ROM, MLB —
   plus the obfuscated `_enc` variants) **and the exact `X-MMe-Client-Info` string** cider sends on
   the delegate call.

**Implementation options (pick one; all satisfy Linux/NixOS + single-binary):**
- **(a) Preferred — enable rustpush's `macos-validation-data` feature and finish the vendored
  `open-absinthe` stub.** `vendor/rustpush/open-absinthe/src/nac.rs::ValidationCtx` is currently
  `todo!()` in `new`/`key_establishment`/`sign` — fill those in (the `HardwareConfig` struct is
  already there and maps cleanly onto cider's `HardwareIdentity`: `product_name`←`product_type`,
  `io_mac_address`←`mac` bytes, `platform_serial_number`←`serial`, `platform_uuid`←`udid`,
  `root_disk_uuid`←*fabricate a stable one*, `board_id`←`board_id`, `os_build_num`←`BUILD_VERSION`,
  `rom`←`mac_rom` bytes, `mlb`←`mlb`). Then flip
  `rustpush = { …, features = ["remote-clearadi", "macos-validation-data"] }` in `Cargo.toml`
  and have `generate_validation_data()` drive `ValidationCtx` (mirroring `vendor/rustpush/src/macos.rs`).
- **(b) Pure-Rust direct implementation** of the v7 signer in `src/` (no emulator dependency): the
  imsg cookbook gives the exact byte layouts (v5 517 B / v7 597 B) and the obfuscated-key labels
  (`Gq3489ugfi`=serial, `Fyp98tpgj`=platform UUID, `kbjfrfpoJU`=root-disk UUID, `oycqAZloTNDm`=ROM,
  `abKPld1EcMni`=MLB). More work, zero new deps.
- **(c) NAC relay** — fetch a ready-made blob from a trusted Mac over an authenticated HTTP bridge
  (rustpush `relay.rs` / Rustpush-Matrix `nac-relay`). Works, but adds a runtime dependency on a
  Mac; acceptable as a fallback, not the default for a self-hosted single binary.

**Freshness (part of R1):** the blob is valid ~15 min and replay-guarded — **mint it at sign-in
time, fresh per attempt**, never carry a login-start blob across the 2FA wait. Currently
`generate_validation_data()` is called once at the top of `login_apple_delegates` (before the 5-retry
terms loop); for a replay-guarded blob, move the mint *inside* the retry loop so each attempt
presents a fresh stamp. (With the current raw-UDID placeholder this is moot, but it matters once
R1 lands.)

### R2 — Make the anisette device-id consistent with the hardware UDID (fixes H2)

**File:** `vendor/rustpush/third_party/apple-private-apis/omnisette/src/anisette_clearadi.rs`
(land as a `patches/` entry, consistent with the existing anisette patches) · **Functions:**
`AnisetteState::with_device_uuid()` / `device_id()` — the provider is now the in-process
`ClearADIClient` (no remote server), so the seed plumbing is its own:

Derive the anisette `keychain_identifier` — and hence `X-Mme-Device-Id` and `X-Apple-I-MD-LU` —
from the **hardware UDID**, so the anisette machine and the NAC-embedded platform UUID are the same
device. Concretely, either:
- seed the provider state with the hardware UDID bytes (as landed:
  `AnisetteState::with_device_uuid(&identity.udid)` seeds `ClearADIClient`); or
- set `keychain_identifier = Uuid::parse_str(&identity.udid)` bytes directly, so
  `device_id()` == the hardware UDID.

**Cost:** this changes the provisioning identity, so the ADI must be **re-provisioned** (wipe
`state_dir/anisette/state.plist` once; the daemon's existing re-provision path handles it). Keep it
stable thereafter (do not regenerate between sign-ins — that's the "new machine every boot"
anti-pattern the reference repos warn about).

**Also (same R2):** add the device UUID to `os_config::get_private_data()` — insert
`("u", Value::String(self.identity.udid.to_uppercase()))` (and keep the existing
MachineName/Model/SerialNumber/MLB/BoardId/ROM) — matching the rustpush `macos.rs` reference so the
IDS registration private data carries the device identity too.

### R3 — Add the macOS hardware headers to the delegate request (fixes H3)

**File:** `vendor/rustpush/src/auth.rs` · **Function:** `login_apple_delegates` (land as a
`patches/` entry)

Add the three macOS hardware headers to the delegate POST, sourced from `os_config`:

```rust
.header("X-Apple-I-SRL-NO", os_config.get_serial_number())
.header("X-Apple-I-MLB",    os_config.get_private_data().get("MLB").and_then(|v| v.as_string()).unwrap_or_default().to_string())
.header("X-Apple-I-ROM",    os_config.get_private_data().get("ROM").and_then(|v| v.as_string()).unwrap_or_default().to_lowercase())
```

(cleaner: expose the MLB/ROM from `os_config` directly, or populate
`login_client_info().hardware_headers` **and** merge them into the delegate request — remember
`hardware_headers` alone only rides the provisioning requests, not the `get_headers()` base set the
delegate call uses). `X-Apple-I-ROM` must be **lowercase hex** (the `macos.rs` reference is
explicit about this).

### R4 — Support: keep the identity stable + clean device records

- Keep the anisette ADI + hardware identity **stable across restarts** (already the case: the
  in-process ClearADI identity is deterministic, bound to the hardware UUID, and persisted under
  `state_dir/anisette/` — there is no server pool to silently rotate away from).
- If many inconsistent device records have accumulated for `cider.cider@icloud.com` from the test
  runs, deregister the stale ones at
  [appleid.apple.com](https://appleid.apple.com) → Devices before/after the fix, so the account's
  device list is clean (the "ghost device" cleanup mackid1993/imessage-cleanup notes). This is
  hygiene, not the 409 fix.

## 5. What contradicts the working assumptions

- **"The anisette device-id just needs to be *a* stable UUID."** Not quite — it must be *the same*
  device the NAC blob attests. Rustpush-Matrix explicitly binds `device_id == platform_uuid`;
  cider's current SHA-of-client-strings derivation produces a coherent-but-unrelated second
  identity. Fixing the blob (R1) without binding the device-id (R2) would still leave a provenance
  mismatch.
- **"Simplified NAS-qualify (raw UDID) is probably fine."** Refuted by the wire-size evidence: a
  real v2 stamp is 597 B / 796 b64 chars; cider's is 48 b64 chars of bare UDID text. Apple's v2
  endpoint parses the stamp and compares the embedded client-info + hardware block; a 48-char raw
  string cannot satisfy that.
- **"Pollution from repeated sign-ins is the cause."** Less likely as the *primary* cause — the
  device-id is stable and the verdict is about device *support*. Pollution is a post-fix cleanup
  concern (R4), and the open-madrid replay-guard 409 is about a *reused blob*, not a reused
  device-id.
- **Endpoint/request shape is *not* the problem.** The v2 body
  (`delegates` + `protocolVersion` + `userInfo{client-id,language,timezone}`,
  `text/x-xml-plist`) and the `signin/v2/login` URL already match the reference shape (confirmed
  against imsg `05` and open-madrid §1.5). The 503 fix (X-Apple-Frame-Id + v2 endpoint) was correct;
  the 409 is purely device-provenance.

## 6. Verification — how to confirm a fix

1. **Rebuild + restart** the daemon in the `cider` tmux session when ready (this research changed
   no source files). Watch for:
   `login_apple_delegates response: status=200 OK content_type=Some("application/xml…")` (or
   `text/x-plist`) **instead of** `409 Conflict`.
2. **The 200 body must be a plist** with top-level `status = 0` and a `delegates` dictionary:
   `com.apple.private.ids` → `service-data.{auth-token, profile-id, realm-user-id}`,
   `com.apple.mobileme` → `service-data.tokens.{mmeAuthToken, …}`. (A 200 whose body fails
   `plist::Value::from_reader` would be the endpoint-shape signature — not expected here.)
3. **Success cascade** in the log: post-login attempt 1 completes → `authenticate_apple` IDS cert
   issued (no `CertError`/6001/6005) → APNs/`APSConnectionResource` connect + Albert activation →
   `IMClient` registers → group-chat messages arrive on the webhook.
4. **Blob-shape check:** confirm the new `X-Mme-Nas-Qualify` decodes to **597 bytes (v7)** / 796
   b64 chars (or 517 / 692 for v5), not the current 48 chars. A quick `base64 -d | wc -c` on the
   logged header value is enough.
5. **Negative control:** temporarily revert `generate_validation_data()` to the raw-UDID placeholder
   and confirm the 409 returns — proves causality rather than correlation.
6. **Device-id consistency check:** confirm the anisette `X-Mme-Device-Id` on the wire now equals
   the hardware UDID (`70A724F7-…`, case-insensitively) and that the NAC blob's embedded platform
   UUID matches it.
7. **Regression watch:** confirm the resume fast-path still skips SRP/2FA, and that the ADI was
   re-provisioned exactly once after the R2 device-id change (not on every restart).