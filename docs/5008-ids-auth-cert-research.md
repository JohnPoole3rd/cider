# IDS 5008 at `id-authenticate-ds-id` — root-cause research

> **Status (2026-12-25): implemented & verified** — fixed by negotiating `protocol-version`
> 1640 (the BlueBubbles-verified end-to-end value) in the IDS auth path; `id-authenticate-ds-id`
> now issues the IDS auth certificate, and the full sign-in chain was verified end-to-end.

Research notes for the cider iMessage↔AI-agent bridge (Linux-only). Scope: the
`authenticateDS` call that exchanges a delegate `auth-token` + CSR for an IDS
auth certificate. No source files were modified; this is findings + a
recommended request shape.

---

## TL;DR / verdict

- **5008 is a request-validation error** in the VCProfileService family (the
  same endpoint family as `authenticateDS`). Historically Apple's own response
  text for 5008 was *"missing required key: <field>"*. The `SED:3:VEN-PROD:…`
  string in the `message` field is **not** the error reason — it is a
  server-side session/transaction tracking record. The numeric `status` is the
  error; do not diagnose from the SED string.
- **The realm-user-id fix is directionally correct** (use the delegate's
  dedicated `realm-user-id`, format `D:<dsid>`, for both the request field and
  the CSR CN input). **But** it is only safe if the fallback (`profile-id`) is
  also in `D:<dsid>` form — add a normalization guard (see §4).
- **Two deterministic divergences from every reference implementation remain**
  and are the most likely *additional* causes of a persistent 5008 even with a
  correct body: `x-protocol-version: 4` (references use 1630/1640/1660) and a
  non-canonical `User-Agent` (references use the bracketed
  `[macOS,<ver>,<build>,<hardware>]` form).
- CSR common-name **case is very unlikely to be the cause**: uppercase and
  lowercase hex SHA-1 are *both* reported working against Apple by different
  implementations. Keep uppercase (majority convention).

---

## 1. What IDS 5008 means (Q1, Q5)

**5008 = request validation failure** (missing or malformed required field /
value). Evidence:

- InsanelyMac thread, Dec 2012 — an empty POST to
  `service.ess.apple.com/.../wa/authenticateUser` (same VCProfileService
  family as `authenticateDS`) returned:
  `message status = 5008, missing required key: username` / `status 5008`.
  <https://www.insanelymac.com/forum/topic/285102-imessage-not-working-icloudinternet-etc-working-changed-bootplist-file-and-networkplist-file-help/page/3/>
- The modern `authenticateDS` lives on the same family:
  `profile.ess.apple.com/WebObjects/VCProfileService.woa/wa/authenticateDS`
  (confirmed by ehmo/imsg `src/ids.rs` constants and fenleon/open-madrid
  `docs/imessage-protocol-spec.md` §1.2, which both pin the
  `id-authenticate-ds-id` bag key to that URL).
- Note: 5008 also appears in a *different* context — rustpush maps `0 | 5008`
  to "delivered" in the send-ack path (`vendor/rustpush/src/ids/identity_manager.rs:1228`).
  That is the message-delivery ack table, not the authenticate endpoint; for
  `authenticateDS` the request-validation meaning is the relevant one.

**The `SED:3:VEN-PROD:<uuid>:<uuid>:<epoch>:<uuid>:<sha256>:EM` message is a
server-side session record, not the error detail.** Evidence:

- open-madrid spec §1.1: *"the response's SED message is a server-side VEN
  session record, not a stamp echo."*
- A MacRumors FaceTime-fix tutorial uses the regex `SED:3:VEN-PROD:.+:EM` as a
  generic matcher for Apple *error* bodies (paired with status 5068), i.e. the
  SED string rides in the `message` field of error responses regardless of the
  actual cause.
  <https://forums.macrumors.com/threads/tutorial-fix-facetime-game-center-login-grinning-squinting-face.2458114/>
- Field reading: `SED` = structured server record; `3` = schema/format version;
  `VEN-PROD` = the VEN (validation/enrollment session service) in production;
  the uuid/epoch/sha256 fields are session + transaction identifiers, a
  timestamp, and a content hash; trailing `EM` is a mnemonic token (the same
  `EM` mnemonic open-madrid records for the status-5003 TLS-gate response).

**Implication:** a deterministic `5008` across retries that each use a *fresh*
delegate token rules out token expiry/staleness (which surfaces as **6008**,
per open-madrid §1.1: *"stale delegate token — dies within hours"*). The cause
is something stable in the request: the realm-user-id **value**, the
`x-protocol-version` **header**, or the `User-Agent` **header** (or, less
likely, the CSR).

---

## 2. Ranked root-cause candidates

| # | Candidate | Likelihood | Why |
|---|-----------|-----------|-----|
| 1 | **realm-user-id value / format** | **High** | 5008 is request-validation. If the delegate omits `realm-user-id` and `profile-id` is *not* `D:<dsid>` (e.g. the raw email), the request sends an invalid realm → deterministic validation failure. The recent fix targets exactly this; see §4 for the guard that makes it robust. |
| 2 | **`x-protocol-version: 4`** | **Medium** | Every modern reference uses a 4-digit IDS protocol version on the `x-protocol-version` header: imsg `1630` (`src/ids.rs::authenticate_ds`), rustpush/BlueBubbles `1640` (open-madrid rev 52: BlueBubbles `id.plist` `protocol_version = 1640`; rustpush relay config `1640`), rustpush test fixtures + zerotistic `1660`. `4` is the *MME delegate* `protocol-version` (the string inside the `delegates` dict of the `signin/v2/login` body) — easy to conflate, but it is not the IDS header value. A stable wrong header value is a plausible deterministic validation failure. |
| 3 | **User-Agent format** | **Medium-low** | Canonical form (open-madrid §1.4, rustpush `get_version_ua`, imsg `device_ua()`): `com.apple.invitation-registration [macOS,<os_version>,<os_build>,<hardware>]`. Cider currently sends `com.apple.invitation-registration Messages 14.0 macOS/14.0 (MacBookPro16,3)` — different style, and **no OS build number**. These are the only identity headers on this call; device/version fingerprint validation could reject a non-canonical UA. |
| 4 | **CSR details (CN case / signature alg)** | **Low** | Cider's CSR matches the field-proven rustpush shape (2048-bit RSA, `sha1WithRSAEncryption`, uppercase hex SHA-1 CN). Both CN cases and both signature algorithms are reported working by different implementations (§3), so neither is a likely *deterministic* 5008 cause. |
| 5 | **Encoding / plist flavor** | **Lowest** | Cider uses XML plist + gzip, which matches all references (§3). Already correct. |

---

## 3. Recommended exact request shape (Q2, Q3, Q4)

Synthesized from theapplewiki "Identity Services", ehmo/imsg (cookbook ch. 05/06
+ `src/ids.rs`), fenleon/open-madrid spec (C54, rev 52), OpenBubbles/rustpush
(`vendor/rustpush/src/auth.rs`), and the zerotistic Linux field report
(status 0 confirmed).

**Endpoint:** resolve `id-authenticate-ds-id` from the bag
`https://init.ess.apple.com/WebObjects/VCInit.woa/wa/getBag?ix=3` →
`https://profile.ess.apple.com/WebObjects/VCProfileService.woa/wa/authenticateDS`.
The bag response is an outer plist whose single `bag` key holds *embedded* plist
data — parse by content, not by content-type (cider's `get_bag` already does
this correctly).

**Headers:**

| Header | Recommended | Notes |
|---|---|---|
| `user-agent` | `com.apple.invitation-registration [macOS,<os_version>,<os_build>,<hardware>]` e.g. `…[macOS,14.0,22A380,MacBookPro16,3]` | Canonical bracketed form (rustpush `get_version_ua` = `[macOS,{version},{os_build_num},{product_name}]`; imsg `device_ua()` = `[macOS,{ver},{build},{hw}]`). **Add an OS build number to the hardware identity.** imsg omits the prefix entirely and also works. |
| `x-protocol-version` | `1640` (or `1630`/`1660`) | 4-digit IDS protocol version. imsg uses `1630` specifically for `authenticateDS`; BlueBubbles works end-to-end with `1640`. **Not `4`.** This value is stored on the `IDSUser` and reused for `id-register` and later calls, so pick one and keep it consistent. |
| `content-encoding` | `gzip` (only if the body is gzipped) | Cider already sets this when gzipping. |
| `content-type` | `application/x-apple-plist` (optional) | imsg sets it; rustpush omits it. Both work. |

Do **not** send `x-auth-*` / `x-push-*` signature headers on this call —
open-madrid C54: *"Signature header sets (§1.4) are NOT applied to authenticate;
only `user-agent`, `x-protocol-version` (Rust adds `content-encoding: gzip`)."*

**Body:** gzipped **XML** plist (not binary — theapplewiki: "non-binary gzipped
plist"; all references use XML for this endpoint):

```xml
<plist version="1.0">
<dict>
  <key>authentication-data</key>
  <dict><key>auth-token</key><string>{delegate IDS auth-token}</string></dict>
  <key>csr</key>
  <data>{base64(DER PKCS#10)}</data>
  <key>realm-user-id</key>
  <string>D:{dsid}</string>
</dict>
</plist>
```

**CSR:**

- 2048-bit RSA, PKCS#10 DER.
- Signature algorithm: `sha1WithRSAEncryption` is field-proven (rustpush +
  zerotistic both got status 0 with it). `sha256WithRSAEncryption` also works
  (imsg enforces it; its cookbook warns SHA-1 → status **6008**, but that is a
  *different* code than 5008 and contradicted by two working implementations —
  treat SHA-1 as acceptable, SHA-256 as a safe alternative).
- **Common Name = hex SHA-1 of the realm-user-id string.** Case: sources
  disagree (open-madrid C54 flags it, → C57): uppercase per theapplewiki +
  rustpush + zerotistic; lowercase per imsg. **Both are reported working**, so
  Apple almost certainly does not enforce case (the CN is a subject name echoed
  into the issued cert). Keep **uppercase** — it is the majority, oldest
  documented, and the convention the field-verified Linux implementer used.
  CN case is therefore *not* a plausible cause of a deterministic 5008.

**Response:** `status` (0 = success) + `cert` (DER, ~2092 bytes per
BlueBubbles/imsg). Cider's `AuthCertResponse` (with `cert` optional via
`serde(default)`) correctly lets error-shaped responses (no cert) reach the
status check — keep that.

---

## 4. Verdict on the realm-user-id fix (Q3)

**The fix is correct in direction, with one guard needed.**

What the delegate actually returns for an Apple ID (email) account
(`com.apple.private.ids` → `service-data`):

- ehmo/imsg ch. 05: `service-data.auth-token`, `profile-id`, **`realm-user-id`
  (`D:<dsid>`)** — i.e. the dedicated realm field is present and is `D:<dsid>`.
- open-madrid rev 52 (BlueBubbles capture): the delegate `serviceData` yields
  `authToken` + `profileId`, and `profileId` **is** the realm user id — their
  state carries `delegateProfileId = D:18580270837`.
- Legacy IMFreedom (`authenticateUser`): `profile-id` = `D:(some number)`.

So for an Apple ID account, **`profile-id` and `realm-user-id` are both (or the
same) `D:<dsid>`** — the email address is *not* the realm. The fix
(prefer `realm-user-id`, fall back to `profile-id`) is right **provided the
fallback value is already `D:<dsid>`**.

**Recommended guard:** after choosing `realm = realm_user_id.unwrap_or(profile_id)`,
normalize it — if it does not start with `D:` (for the Apple/DS user type),
construct `D:<dsid>` using the DSID from the GSA response (`spd["DsPrsId"]`,
per open-madrid §1.5) or the delegate's `dsid`. Feed that *same* final string
to both the `realm-user-id` request field and the CSR CN (hex SHA-1 of it) —
cider already does this consistently, which is correct. Log the raw delegate
`service-data` fields (the debug line added in `authenticate_apple`) to confirm
which fields Apple actually returns for this account before/after the change.

For phone-number accounts the realm is `P:<E164>` against
`id-authenticate-phone-number` — cider's `authenticate_phone` already does this.

---

## 5. Other pitfalls (Q4)

- **Don't conflate the two "protocol version" fields.** The delegate request
  body carries `protocol-version: 4` (a *string*) inside the `delegates` dict
  of the `signin/v2/login` plist — that is the MME delegate protocol version.
  The IDS `x-protocol-version` **header** on `authenticateDS`/`id-register` is
  a different value (1630/1640/1660). Cider currently sends `4` on the header —
  fix this (§2 #2).
- **Gzip:** when gzipping the body, set `content-encoding: gzip` (cider does).
  Gzip is optional at this endpoint — imsg sends raw XML with no
  content-encoding and still works — but if you gzip, the header is required.
  `mtime=0` in the gzip header (zerotistic / open-madrid `GzipMtime0`) is a nice
  determinism touch, not a requirement.
- **Plist flavor:** XML, not binary, for this endpoint (all references;
  theapplewiki explicitly says "non-binary"). Cider's `plist_to_buf` →
  `to_writer_xml` is correct.
- **Bag URL / parsing:** `getBag?ix=3`, key `id-authenticate-ds-id`; the bag
  has a TTL (`bag-expiry-timestamp`, ~17 days observed) — cider caches per
  process, which is fine. Parse the embedded `bag` plist by content; Apple's
  content-type labels are unreliable (open-madrid §1.2).
- **Token freshness:** the delegate `auth-token` is short-lived (dies within
  hours → **6008** if stale, per open-madrid §1.1). Cider mints a fresh delegate
  per attempt — good; the deterministic 5008 (vs 6008) confirms staleness is
  *not* the current cause.
- **TLS:** `profile.ess.apple.com` chains to Apple Root CA / Apple Root CA G3,
  which Linux `certifi` bundles sometimes miss (zerotistic hit this). Cider
  already reaches the endpoint, so its trust store is adequate — but pin Apple
  roots rather than the system store if this ever regresses.
- **Success shape:** `status == 0` + DER `cert` (~2092 B). A `message` field
  (often a SED record) may be present even on success — only `status` matters.

---

## 6. Sources

- theapplewiki "Identity Services" — bag URL, CSR (uppercase hex SHA-1 CN),
  body keys, headers, `id-authenticate-ds-id` auth-data.
  <https://theapplewiki.com/wiki/Identity_Services>
- ehmo/imsg cookbook ch. 05 (MME delegates) & 06 (IDS registration) +
  `src/ids.rs` (`authenticate_ds`, bag keys, UA, `x-protocol-version: 1630`).
  <https://github.com/ehmo/imsg> · DeepWiki:
  <https://deepwiki.com/ehmo/imsg/3.2-ids-registration-sep-baa-signer-and-phone-numbers>
- fenleon/open-madrid `docs/imessage-protocol-spec.md` (C54 auth certs, rev 52
  BlueBubbles `D:<dsid>` / `protocol_version = 1640`, SED = VEN session record).
  <https://github.com/fenleon/open-madrid>
- OpenBubbles/rustpush `src/auth.rs` (CSR SHA-1, uppercase CN, realm-user-id
  field, gzip + `content-encoding`), vendored at
  `vendor/rustpush/`.
- zerotistic, "Reverse-engineering Find My People … on Linux" (field-verified
  status 0: SHA-1 CSR, uppercase CN, `realm-user-id = profile_id`, XML+gzip,
  protocol 1660). <https://zerotistic.blog/posts/find-my-people-linux/>
- InsanelyMac (2012): 5008 = "missing required key" on VCProfileService.
- MacRumors FaceTime/Game Center login tutorial: `SED:3:VEN-PROD:.+:EM` error-body regex.
- IMFreedom KB (legacy `authenticateUser` / `idsProvisionEmails` shapes).
  <https://kb.imfreedom.org/protocols/imessage/>