# 503 on the idmsa delegate endpoint — root-cause research & fix plan

> **Status (2026-12-25): implemented & verified** — fixed by adding the `X-Apple-Frame-Id`
> header and moving the delegate endpoint to
> `https://setup.icloud.com/setup/signin/v2/login`; the delegate step now returns 200, and the
> full sign-in chain was verified end-to-end.

Date: 2026-12-24 · Scope: sustained `503 Service Unavailable` (`text/html`) from
`login_apple_delegates` during the post-login delegate step, while the GSA
sign-in (SRP + 2FA) leg succeeds.

## 1. What the logs actually show

From `/tmp/opencode/cider-run.log` and `/tmp/opencode/cider-run.503.log`:

- The delegate POST connects to `idmsa.apple.com` (17.179.252.x), TLS is fine,
  the request flushes (~2.3 KB), and the edge replies with a **6-header,
  1061-byte, `text/html` body** — every single attempt, 15/15 post-login
  attempts, over ~10 minutes, with `Connection: close` fresh sockets each time.
- The immediately preceding `setup.icloud.com` leg (`request_update_account`)
  returns 200 with an empty body. So the icloud.com edge is healthy; only the
  **idmsa host** is 503-ing.
- The 1061-byte HTML matches Apple's stock nginx-style 503 page
  (`<title>503 Service Temporarily Unavailable</title> … <hr><center>Apple</center>`
  plus "padding to disable MSIE friendly error page" comments) — i.e. an edge
  rejection, **not** an application-level plist error.

## 2. Ranked root-cause hypotheses

### H1 (most likely): Missing `X-Apple-Frame-Id` — a new idmsa edge requirement (Dec 2026)

Since **2026-12-11**, Apple's idmsa edge answers `idmsa.apple.com/appleauth/auth/*`
requests with a bare 503 HTML page (exactly the ~1 KB `text/html` we see) when the
request lacks an `X-Apple-Frame-Id` header. This is *not* rate limiting:

- icloudpd issue [#1557](https://github.com/icloud-photos-downloader/icloud_photos_downloader/issues/1557):
  "for one account, from **any IP, machine and version**, while browser login works";
  spaced-out retries over ~2 h gave the identical 503 every time.
- Fix confirmed by multiple independent users: send `X-Apple-Frame-Id`
  (pyicloud precedent: [timlaing/pyicloud#164](https://github.com/timlaing/pyicloud/pull/164) —
  it sends the *same value* as `X-Apple-OAuth-State`; ILW8's one-liner in
  `src/pyicloud_ipd/base.py`: `"X-Apple-Frame-Id": self.client_id`).
- Merged as icloudpd PR [#1559](https://github.com/icloud-photos-downloader/icloud_photos_downloader/pull/1559)
  (release 1.36.2, Dec 12 2026), with confirmed before/after tests against a real
  account. Same fix propagated to icloudpy (#232), Raycast #35714, gcobb321/icloud3 #756,
  google-photos-backup #95 — all "send X-Apple-Frame-Id" hotfixes in Dec 2026.

cider's `login_apple_delegates` sends anisette headers, `X-Mme-*`, `X-Apple-ADSID`,
basic auth — but **no `X-Apple-Frame-Id`**. This explains the *sustained* 503
across every retry/backoff variant already tried: those mitigations touch
connection reuse and timing, never the required header set.

### H2 (likely contributing / will bite next): Wrong endpoint for a plist v2 delegate request

`src/os_config.rs::get_login_url()` returns
`https://idmsa.apple.com/appleauth/auth/signin` — that is the **web-UI JSON
sign-in endpoint** (what icloud.com browser login POSTs to). But
`login_apple_delegates` sends the **v2 plist delegate request** (`V2AuthRequest`:
`delegates` + `protocol-version` + `user-info`, `Content-Type: text/x-xml-plist`)
and expects a **plist** response with a `delegates` dictionary. That request shape
belongs on the buddyml/setup.icloud.com endpoint. Upstream rustpush (and every
fork: Rustpush-Matrix, hermes-rustpush-imessage, BlueBubbles' imessage-bridge)
uses:

```
https://setup.icloud.com/setup/signin/v2/login
```

(rustpush commit a7fab473 migrated it from the older
`https://setup.icloud.com/setup/prefpane/loginDelegates` to `signin/v2/login`).
The open-madrid protocol spec also documents `signin/v2/login` as the classic
delegate endpoint. Even if H1's 503 disappears on idmsa, a 200 from
`/appleauth/auth/signin` would be JSON, and `plist::Value::from_reader` would
then fail — so the endpoint override should be reverted regardless.

Note: the icloud.com edge in the same run already handled the
`request_update_account` leg fine, so moving the delegate POST there is low-risk.

### H3 (unlikely): Genuine rate-limiting / edge degradation

The evidence argues against it: the 503 is deterministic (100% of attempts,
across ~10 min, fresh TCP connections, TLS session resumption notwithstanding),
and the public reports of the same symptom on idmsa in Dec 2026 attribute it to a
missing header, not throttling. The current retry/backoff scheme
(5 inner attempts, 2^n s capped at 15 s; 15 outer attempts, 2^n s capped at 90 s
in `src/transport.rs`) would already ride out a real transient degradation of
this duration, and did not. Keep a jittered backoff as cheap insurance, but do
not expect patience alone to fix H1/H2.

## 3. Concrete recommendations (ranked)

### R1 — Add `X-Apple-Frame-Id` to the delegate request (fixes H1)

**File:** `vendor/rustpush/src/auth.rs` · **Function:** `login_apple_delegates`

Hoist the client id out of the request literal so the same value can go in both
the body and the header:

```rust
let client_id = Uuid::new_v4().to_string().to_uppercase();
let request = V2AuthRequest {
    delegates: Value::Dictionary(...),          // unchanged
    protocol_version: "1.0".to_string(),
    user_info: V2AuthUserInfo {
        client_id: client_id.clone(),           // was inline
        language: "en-US".to_string(),
        timezone: "America/New_York".to_string(),
    },
};
// ...
let resp = REQWEST.post(os_config.get_login_url())
    .header("Accept-Encoding", "gzip")
    .header("Content-Type", "text/x-xml-plist")
    .header("User-Agent", user_agent.clone())
    .header("X-Mme-Client-Info", client_info.clone())
    .header("X-Mme-Nas-Qualify", nas_qualify.clone())
    .header("X-Apple-ADSID", adsid.clone())
    .header("X-Apple-Frame-Id", client_id.clone())   // NEW — required by idmsa edge since Dec 2026
    .header("Connection", "close")
    .headers(anisette_headers.clone())
    .basic_auth(username.clone(), Some(pet.clone()))
    .body(body.clone())
    .send().await?;
```

Value semantics: pyicloud sends the same value as its OAuth state/client-id —
any stable per-request identifier works; do **not** reuse the anisette
device-id here. Since the vendored tree is patched via `patches/`, land this as a
patch entry consistent with the existing `Connection: close` + retry-loop patches.
(Reminder: do **not** run `rustfmt` in the vendor repo — per its AGENTS.md.)

### R2 — Point `get_login_url()` back at the v2 delegate endpoint (fixes H2)

**File:** `src/os_config.rs` · **Function:** `get_login_url()`

```rust
fn get_login_url(&self) -> &'static str {
    // plist v2 delegate login (what V2AuthRequest's shape targets); the idmsa
    // /appleauth/auth/signin endpoint is the web-UI JSON flow and answers the
    // plist delegate request with an HTML edge error.
    "https://setup.icloud.com/setup/signin/v2/login"
}
```

If R1 is also applied, the header is harmless on setup.icloud.com and keeps both
hosts covered (Apple has been rolling the idmsa requirement out across its auth
edges; the icloudpd 503 page was byte-identical in shape to ours).

### R3 — Log the 503 response body (diagnostics, do this regardless)

**File:** `vendor/rustpush/src/auth.rs` · **Function:** `login_apple_delegates`

Currently only `status` and `content_type` are logged, so the HTML body (which
distinguishes an edge rejection from an app error) is discarded. After reading
`resp.text()`:

```rust
if status.is_server_error() {
    debug!("login_apple_delegates 5xx body: {:.512}", text.chars().take(512).collect::<String>());
    last_err = Some(PushError::StatusError(status));
    continue;
}
```

### R4 — Optional cleanups once R1/R2 land

- **Jittered backoff:** the current pure exponential schedules can sync retries
  across the inner/outer loops; add `+rand` jitter (the crate already pulls `rand`)
  to both loops in `login_apple_delegates` and `src/transport.rs`. Low priority —
  H1/H2 mean timing is not the blocker.
- **`Connection: close`:** keep it (cheap, and guards a known class of edge
  misbehavior), but note it was never the cause.
- If the resume fast-path keeps the PET fresh, the delegate step is the only
  post-login network dependency; no alternative non-delegate path exists for the
  MME tokens (`get_mme_token` requires the delegate `service_data`), so
  establishing the MME session without this call is not viable.

## 4. What contradicts the working assumptions

- "Sustained 503s point to rate-limiting or edge degradation" — the public
  evidence for the identical symptom (same status, same `text/html`, same
  ~1 KB Apple error page) on idmsa in Dec 2026 says it is a **deterministic
  missing-header rejection** affecting every IP/account/version, not a throttle.
  Patience alone will not fix it.
- The 5 retries already tried all varied *connection* and *timing* properties;
  none varied the **header set** or the **endpoint**, which is where the actual
  gap is.

## 5. Verification

1. Rebuild and restart the daemon (do it in the `cider` tmux session when ready;
   this research changed no files). Watch for:
   `login_apple_delegates response: status=200 OK content_type=Some("text/xml")`
   (or `application/x-plist`), instead of `503 … text/html`.
2. Success cascade in the log: post-login attempt 1 completes → `authenticate_apple`
   IDS cert issued (no `CertError`) → APNs/push connection opens → group chat
   messages arrive on the webhook.
3. Negative control: temporarily drop `X-Apple-Frame-Id` and confirm the 503
   returns (proves causality rather than correlation).
4. If a 200 arrives but plist parsing fails, that is the H2 signature
   (JSON from the web endpoint) — apply R2's endpoint change.
5. Regression watch: confirm the resume fast-path still skips SRP/2FA and that
   the delegate call is the only thing that changed on the wire (compare
   `hyper::proto::h1::io` "flushed N bytes" sizes before/after).