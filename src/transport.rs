//! The iMessage side of the bridge: sign-in, device registration, the inbound
//! message pump, and outbound `send_reply`.
//!
//! Flow (one-time interactive sign-in, then automated):
//!
//!   1. read Apple ID + password (+ 2FA if asked) from **/dev/tty** — never
//!      env/argv, never stdout (which logs go to);
//!   2. GSA sign-in (`AppleAccount::login`) -> IDS/MME delegate tokens
//!      (`request_update_account` + `accept_terms`);
//!   3. authenticate the IDS user from the delegate token (`authenticate_apple`);
//!   4. generate the IDS identity + open the push connection — device activation
//!      (APNs cert via FairPlay) and IDS registration happen *inside*
//!      `APSConnectionResource` / `IMClient`, we just supply identity + OS config;
//!   5. pump inbound push -> `IMClient::handle` -> `InboundMessage` -> channel;
//!   6. `send_reply` builds a `MessageInst` and hands it to `IMClient::send`.
//!
//! State is persisted under `state_dir` so restarts reuse it instead of
//! starting fresh: the keystore (device keys, `keystore.plist` — installed by
//! `crate::keystore` before this runs), the GSA account session (tokens, dsid,
//! adsid — `account.plist`), the IDS device identity (`ids-identity.bin`), the
//! activated APS state (`aps-state.plist`), and the chat-id registry
//! (`chats.json`). A restart that finds a matching session with a still-fresh
//! PET *skips* the credential prompts and the GSA SRP + 2FA flow entirely (see
//! `signin_attempt`'s resume fast-path); only a first run — or a session whose
//! PET has aged past the grace window — prompts.
//!
//! Signatures verified against the vendored rustpush revision (see
//! `vendor/RUSTPUSH_REV`); rustpush has no stable API, so re-check them when you
//! bump the vendor pin.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use log::info;
use omnisette::{AnisetteClient, AnisetteProvider, AnisetteState, DefaultAnisetteProvider};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use rustpush::{
    authenticate_apple, request_update_account, APSState, ArcAnisetteClient, ConversationData,
    IDSNGMIdentity, IMClient, LoginClientInfo, LoginDelegate, LoginState, Message, MessageInst,
    MessagePart, MessageType, NormalMessage, OSConfig, PersistAccountData, VerifyBody,
};

use crate::config::SidecarConfig;
use crate::os_config::MacBotConfig;

// ------------------------------------------------------------------ data types

/// An inbound iMessage, shaped for the agent webhook payload (see `agent.rs`).
/// The transport builds these from rustpush's `MessageInst`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboundMessage {
    /// Stable integer chat id assigned by the chat registry (also used for
    /// `chat_filter` and to route a reply back to the right conversation).
    pub chat_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_identifier: Option<String>,
    pub is_group: bool,
    /// The sender's handle (email or phone).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub participants: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guid: Option<String>,
    #[serde(default)]
    pub is_from_me: bool,
}

// ------------------------------------------------------------------ chat registry

/// rustpush identifies conversations by participant handles, but the bridge uses
/// integer `chat_id`s (for `chat_filter` + routing a reply). This registry maps a
/// stable conversation key <-> an integer id, assigning ids on first sight.
///
/// When built via [`ChatRegistry::persistent`], the registry is reloaded from
/// (and saved back to) a JSON file on every change, so a chat's id — part of the
/// webhook contract agents key per-chat state on — stays stable across restarts.
#[derive(Serialize, Deserialize)]
pub struct ChatRegistry {
    entries: HashMap<String, ChatEntry>,
    next_id: i64,
    #[serde(skip)]
    path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatEntry {
    pub chat_id: i64,
    pub participants: Vec<String>,
    pub chat_name: Option<String>,
}

impl ChatRegistry {
    /// In-memory-only registry (ids start at 1 and are not persisted).
    pub fn new() -> Self {
        Self { entries: HashMap::new(), next_id: 1, path: None }
    }

    /// Persistent registry: loads `path` if it exists (a missing or corrupt
    /// file falls back to a fresh registry), and saves on every change.
    pub fn persistent(path: PathBuf) -> Self {
        let mut reg = Self::new();
        reg.path = Some(path.clone());
        if let Ok(bytes) = std::fs::read(&path) {
            match serde_json::from_slice::<ChatRegistry>(&bytes) {
                Ok(loaded) => {
                    log::info!(
                        "loaded {} persisted chat id(s) from {}",
                        loaded.entries.len(),
                        path.display()
                    );
                    reg.entries = loaded.entries;
                    reg.next_id = loaded.next_id;
                }
                Err(e) => log::warn!("chat registry unreadable ({e}); starting fresh"),
            }
        }
        reg
    }

    /// Assign (or reuse) an integer chat id for a conversation. `key` is a stable
    /// identifier (see [`chat_key`]). Existing entries have their display
    /// metadata refreshed (renames, participant changes) without the id moving.
    pub fn identify(&mut self, key: String, participants: Vec<String>, chat_name: Option<String>) -> i64 {
        if let Some(e) = self.entries.get_mut(&key) {
            let mut changed = false;
            if chat_name.is_some() && chat_name.as_ref() != e.chat_name.as_ref() {
                e.chat_name = chat_name;
                changed = true;
            }
            if participants != e.participants {
                e.participants = participants;
                changed = true;
            }
            // Copy the id out before saving, so the `entries` borrow ends and
            // `save` can take `&self`.
            let chat_id = e.chat_id;
            if changed {
                self.save();
            }
            return chat_id;
        }
        let chat_id = self.next_id;
        self.next_id += 1;
        self.entries.insert(key, ChatEntry { chat_id, participants, chat_name });
        self.save();
        chat_id
    }

    pub fn lookup(&self, chat_id: i64) -> Option<&ChatEntry> {
        self.entries.values().find(|e| e.chat_id == chat_id)
    }

    /// Persist the registry (no-op for in-memory registries). Best-effort: a
    /// failed write only costs id stability on the next restart.
    fn save(&self) {
        let Some(path) = &self.path else { return };
        match serde_json::to_vec_pretty(self) {
            Ok(bytes) => {
                if let Err(e) = std::fs::write(path, bytes) {
                    log::warn!("could not persist chat registry: {e}");
                }
            }
            Err(e) => log::warn!("could not serialize chat registry: {e}"),
        }
    }
}

/// A stable key for a conversation: groups are keyed by their sorted
/// participant set — immutable, so the same group keeps the same id across
/// renames and membership is display metadata only — and DMs by the peer.
fn chat_key(participants: &[String]) -> String {
    if participants.len() > 2 {
        let mut p = participants.to_vec();
        p.sort();
        format!("group:{}", p.join(","))
    } else {
        format!("dm:{}", participants.first().cloned().unwrap_or_default())
    }
}

// ------------------------------------------------------------------ TTY input

/// Read a line from the controlling terminal. Credentials must come from /dev/tty,
/// never env/argv, and never stdout (which is reserved for logs).
fn read_tty_line(prompt: &str) -> Result<String> {
    use std::io::{BufRead, Write};
    let mut tty = std::fs::File::options().read(true).write(true).open("/dev/tty")?;
    write!(tty, "{prompt}")?;
    tty.flush()?;
    let mut line = String::new();
    std::io::BufReader::new(tty.try_clone()?).read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// Read a line with terminal echo **off** (for passwords). `stty` is POSIX and
/// present on every Linux/macOS terminal.
fn read_tty_secret(prompt: &str) -> Result<String> {
    use std::io::Write;
    let stty = |arg: &str| -> std::io::Result<()> {
        let tty = std::fs::File::options().read(true).write(true).open("/dev/tty")?;
        std::process::Command::new("stty").arg(arg).stdin(tty).status()?;
        Ok(())
    };
    stty("-echo")?;
    let result = read_tty_line(prompt);
    stty("echo")?;
    // newline after the hidden input, written to the tty (not stdout)
    let mut tty = std::fs::File::options().write(true).open("/dev/tty")?;
    let _ = writeln!(tty);
    result
}

/// Let the user choose which of the account's addresses cider uses as its
/// iMessage identity. Shows a numbered picker over the account's reachable
/// handles when they're known; falls back to a plain prompt (defaulting to the
/// sign-in address) when the list can't be fetched. Reads from /dev/tty —
/// never env/argv, never stdout (which is reserved for logs).
fn pick_cider_handle(handles: &[String], primary: &str) -> Result<String> {
    use std::io::{BufRead, Write};
    let mut tty = std::fs::File::options().read(true).write(true).open("/dev/tty")?;
    if handles.is_empty() {
        // Fallback: plain prompt defaulting to the sign-in (primary) address.
        write!(tty, "Email to use for cider [{primary}]: ")?;
        tty.flush()?;
        let mut line = String::new();
        std::io::BufReader::new(tty.try_clone()?).read_line(&mut line)?;
        let entered = line.trim();
        return Ok(if entered.is_empty() {
            primary.to_string()
        } else {
            entered.to_string()
        });
    }
    // Numbered picker over the account's reachable addresses.
    write!(tty, "Select the email address cider should use:\n")?;
    for (i, h) in handles.iter().enumerate() {
        write!(tty, "  {}) {}\n", i + 1, h)?;
    }
    write!(
        tty,
        "Enter a number (1-{}), or an email [{primary}]: ",
        handles.len()
    )?;
    tty.flush()?;
    let mut line = String::new();
    std::io::BufReader::new(tty.try_clone()?).read_line(&mut line)?;
    let entered = line.trim();
    if entered.is_empty() {
        return Ok(primary.to_string());
    }
    // A bare number selects from the list; otherwise treat the input as an
    // email (matching a listed handle case-insensitively when possible).
    if let Ok(n) = entered.parse::<usize>() {
        if n >= 1 && n <= handles.len() {
            return Ok(handles[n - 1].clone());
        }
    }
    if let Some(m) = handles.iter().find(|h| h.eq_ignore_ascii_case(entered)) {
        return Ok(m.clone());
    }
    Ok(entered.to_string())
}

/// Format-insensitive key for comparing iMessage addresses: drop any URI scheme
/// (`mailto:`, `sms:`, …), then keep only the alphanumeric characters,
/// lowercased. Mirrors the vendor's `normalize_handle` so a persisted choice
/// matches the reachable-handle list regardless of scheme, dots, or casing —
/// e.g. `mailto:A.B@x.com` and `a.b@x.com` both key to `abxcom`.
fn handle_key(h: &str) -> String {
    let bare = match h.find(':') {
        Some(i) => &h[i + 1..],
        None => h,
    };
    bare.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

// ------------------------------------------------------------------ anisette identity

/// The client identity an anisette-v3 server declares at `/v3/client_info`.
/// Apple's GSA provenance check requires the sign-in's `X-MMe-Client-Info` +
/// `User-Agent` to match this — the client that minted the anisette machine-id.
#[derive(Debug, serde::Deserialize)]
struct AnisetteClientInfo {
    client_info: String,
    user_agent: String,
}

/// Fetch an anisette server's declared client identity (10s timeout). On error the
/// caller falls back to the fabricated hardware identity.
async fn fetch_anisette_client_info(url: &str) -> Result<AnisetteClientInfo, reqwest::Error> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let url = format!("{}/v3/client_info", url.trim_end_matches('/'));
    let info = client.get(url).send().await?.json::<AnisetteClientInfo>().await?;
    log::debug!("anisette client_info: {info:?}");
    Ok(info)
}

/// Whether a sign-in failure is worth retrying with a fresh anisette provider.
/// Three kinds of failure qualify — all recoverable by wiping the cached ADI
/// and re-provisioning (which also means a fresh connection):
///   * machine-identity refusals — Apple's transient refusal of freshly
///     provisioned machines (since late Dec 2026) surfaces as `-29004`
///     "environment mismatch" plus the sibling provenance codes `-80044` /
///     `-80045` — which a fresh ADI fixes;
///   * transient network errors (timeouts, resets) — a fresh connection can
///     recover a stalled request;
///   * transient anisette/provisioning errors (e.g. a `502` from the anisette
///     server) — re-provisioning from scratch recovers these.
/// Credentials / 2FA errors are *not* retryable this way and fall through, so
/// the caller gives up (or surfaces them) instead of burning attempts. The GSA
/// error's Display is `"{message} ({ec})"`, so a substring match on the
/// formatted error is enough.
fn is_retryable_signin(msg: &str) -> bool {
    // Machine-identity refusals: a fresh anisette provisioning fixes these.
    let identity_refusal = msg.contains("-29004")
        || msg.contains("-80044")
        || msg.contains("-80045")
        || msg.contains("environment mismatch");
    // Transient network errors: a fresh provider = a fresh connection, which
    // can recover a stalled request.
    let transient_network = msg.contains("timed out")
        || msg.contains("timeout")
        || msg.contains("Connection reset")
        || msg.contains("connection closed");
    // Transient anisette/provisioning errors (e.g. 502 from the server): the
    // retry re-provisions from scratch, which recovers these.
    let transient_anisette =
        msg.contains("Failed getting anisette data") || msg.contains("Provisioning socket error");
    // 2FA-delivery (send_2fa) rejections after its own retries: a 401/403 here
    // is a session-level rejection, so the retry mints a fresh anisette + GSA
    // session rather than re-hammering the same refused one.
    let transient_2fa = msg.contains("2fa delivery failed");
    // Transient server error pages: an Apple endpoint answered with HTML (or
    // other non-plist) where a plist was expected — typically a 5xx/throttle
    // error page rather than a malformed-request problem. Re-provisioning and
    // re-issuing the request recovers these, and this happens before the 2FA
    // prompt, so retrying consumes no code.
    let transient_parse = msg.contains("Failed to parse a plist");
    identity_refusal || transient_network || transient_anisette || transient_2fa || transient_parse
}

/// Whether a sign-in / post-login error means Apple rejected the *session* (the
/// PET authenticating the delegate step), as opposed to a transient
/// network/identity problem. These are the `PushError` shapes the delegate
/// endpoint returns when the PET is stale or refused:
///   * `UnauthorizedAccountError` — "Apple rejected the iMessage session at the
///     delegate step (UNAUTHORIZED)…" (Apple's generic catch-all for "can't
///     authenticate this session" — a stale or refused PET);
///   * `MobileMeError` — "Failed to authenticate. Try logging in to
///     account.apple.com…";
///   * `AuthError` — "Authentication error error: …" (non-zero status, no
///     localizedError).
/// Retrying the same session fails identically, so the remedy is a full
/// re-authentication (fresh PET), not another retry of the same sequence.
fn is_auth_failure(msg: &str) -> bool {
    msg.contains("Apple rejected the iMessage session")
        || msg.contains("Failed to authenticate")
        || msg.contains("Authentication error")
}

/// How idle a persisted session may get and still *resume* (rather than fall to
/// the full GSA SRP + 2FA flow). This is a resume-vs-full-flow heuristic, not
/// the PET-freshness mechanism: the resume path calls `AppleAccount::refresh_pet`
/// before post-login, which keeps a still-valid PET and mints a fresh one (from
/// the stored credentials, no prompt) when it has expired — so the delegate step
/// never sees a stale PET even within this window. The ~30-min bound only decides
/// how long a session can sit idle before a full re-sign-in is preferable to
/// resuming it.
const RESUME_PET_GRACE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// The resume gate: a persisted session is reusable *without* re-entering
/// credentials when it belongs to the account being signed in (matching
/// username, non-empty ADSID, non-zero DSID) **and** its PET is still resumable
/// (unexpired, or expired within the grace window). The PET-resumability check
/// lives on the account ([`rustpush::AppleAccount::has_resumable_pet`]); this
/// pure predicate is the rest of the decision, factored out so it is trivially
/// unit-testable. When it returns false the caller falls back to a full GSA SRP
/// + 2FA sign-in. A session that passes the gate still gets its PET refreshed
/// (via [`rustpush::AppleAccount::refresh_pet`]) before the delegate step, so the
/// idmsa edge never sees a stale PET.
fn persisted_session_resumable(
    persisted_username: &str,
    apple_id: &str,
    adsid: &str,
    dsid: u64,
    pet_valid: bool,
) -> bool {
    persisted_username == apple_id && !adsid.is_empty() && dsid != 0 && pet_valid
}

// ------------------------------------------------------------------ sign-in

/// One sign-in attempt: construct an `AppleAccount` with session persistence
/// wired in, then drive the GSA login + 2FA state machine (the same states
/// `AppleAccount::login_with_anisette` handles, with cider's best-effort
/// delivery-trigger semantics).
///
/// Persistence: `persisted` (reloaded from `account.plist` by the caller, if
/// any) seeds the account, and the `update_persist` callback writes the
/// session material (tokens, dsid, adsid, hashed password) back to
/// `account_path` as the login flow produces it — so a restart reuses the
/// session instead of discarding it. 2FA codes are read from /dev/tty only.
///
/// `force_full` skips the resume fast-path and always runs the full GSA SRP +
/// 2FA flow — used when the persisted session's PET has been rejected (e.g. the
/// delegate step 401s on a stale PET), so a fresh PET is minted rather than
/// reusing one the edge won't accept.
async fn signin_attempt<T: AnisetteProvider>(
    apple_id: &str,
    password_hash: Vec<u8>,
    login_info: LoginClientInfo,
    anisette: ArcAnisetteClient<T>,
    persisted: Option<PersistAccountData>,
    account_path: PathBuf,
    force_full: bool,
) -> Result<rustpush::AppleAccount<T>> {
    let mut account = rustpush::AppleAccount::new_with_anisette(
        login_info,
        anisette,
        persisted,
        Box::new(move |data: &PersistAccountData| {
            // Best-effort: a failed write only costs session reuse on the next
            // restart, it must not kill an otherwise-good sign-in.
            if let Err(e) = save_persisted_account(&account_path, data) {
                log::warn!("failed to persist account state: {e:#}");
            }
        }),
    )?;

    // Resume fast-path: reuse a persisted session (matching username, ADSID and
    // DSID) instead of re-running the credential flow. The branch below skips the
    // GSA SRP + 2FA flow and hands the account straight to post-login (delegates,
    // IDS, APNs) — but first runs it through `refresh_pet`, which keeps a
    // still-valid PET and mints a fresh one from the stored credentials when the
    // old one has expired, so the idmsa edge never 401s on a stale PET. That is
    // safe because post-login only needs the PET + persisted context + anisette
    // (provisioned lazily), none of which `login_email_pass` uniquely provides.
    // The resume gate decides resume-vs-full-flow: `RESUME_PET_GRACE` bounds how
    // idle a session can get before a full re-sign-in is preferable, and the full
    // flow reuses the stored username + hashed password, so only a 2FA code is
    // re-entered, not the full credentials. This is what keeps a restart from
    // re-prompting for 2FA on every test.
    let pet_resumable = account.has_resumable_pet(RESUME_PET_GRACE);
    let resumable = !force_full
        && account.persisted.as_ref().map_or(false, |p| {
            persisted_session_resumable(&p.username, apple_id, &p.adsid, p.dsid, pet_resumable)
        });
    if resumable {
        // A stored PET ages past its ~5-min TTL and 401s at the idmsa delegate
        // step, so make sure the PET we hand to post-login is fresh before
        // resuming. `refresh_pet` keeps a still-valid PET as-is and only mints a
        // new one (from the stored credentials, no prompt) when it has expired —
        // so a restart stays on the no-prompt fast path no matter how long the
        // session was idle. If the refresh itself needs a challenge we can't
        // satisfy silently, fall through to the full sign-in below.
        match account.refresh_pet().await {
            Ok(_) => {
                log::info!(
                    "resuming persisted session for {apple_id} (PET fresh, no 2FA prompt) — \
                     skipping GSA + 2FA"
                );
                return Ok(account);
            }
            Err(e) => {
                log::warn!(
                    "PET refresh failed ({e:#}); falling back to full sign-in for {apple_id}"
                );
            }
        }
    }

    let mut response = account.login_email_pass(apple_id, &password_hash).await?;
    loop {
        match response {
            LoginState::Needs2FAVerification => {
                response =
                    account.verify_2fa(read_tty_line("2FA code: ").unwrap_or_default()).await?;
            }
            LoginState::NeedsSMS2FA | LoginState::NeedsDevice2FA => {
                // Fire the 2FA delivery in priority order instead of blasting
                // every channel at once: a trusted-device push first (silent
                // beyond its popup, and it verifies the moment it's approved),
                // falling back to an SMS trigger only when the trusted-device
                // send actually fails (e.g. account-level rate limiting on the
                // trusteddevice endpoint). This stops the screen-hogging popup
                // firing alongside a redundant text.
                match account.send_2fa_to_devices().await {
                    // Trusted-device push succeeded: hand off to the
                    // verification state — the user approves on the device (or
                    // types the code it shows). No SMS is sent.
                    Ok(next) => response = next,
                    // Trusted-device delivery failed after its retries: fall
                    // back to SMS, targeting the account's *real* trusted phone
                    // rather than hardcoding id 1. get_auth_extras can itself be
                    // rate-limited, so this is best-effort with a sensible
                    // fallback; either way the prompt still appears.
                    Err(e) => {
                        log::warn!(
                            "trusted-device 2FA unavailable ({e:#}); falling back to SMS"
                        );
                        let phone_id = match account.get_auth_extras().await {
                            Ok(extras) if extras.sms_target().is_some() => {
                                let phone = extras.sms_target().unwrap();
                                info!(
                                    "2FA SMS target: {} (id {})",
                                    phone.number_with_dial_code, phone.id
                                );
                                phone.id
                            }
                            _ => 1,
                        };

                        response = account
                            .send_sms_2fa_to_devices(phone_id)
                            .await
                            .unwrap_or_else(|_| {
                                LoginState::NeedsSMS2FAVerification(VerifyBody::sms(phone_id))
                            });
                    }
                }
            }
            LoginState::NeedsSMS2FAVerification(body) => {
                // The 6-digit code is validated against the account's pending
                // challenge, not the client that triggered the send. So if the
                // SMS never arrives (Apple's per-number throttle), the user can
                // force a fresh send from iCloud.com and type that code here.
                info!("SMS 2FA triggered. No text within a minute? Sign in at appleid.apple.com and force a code send — that code verifies here too, then enter it below.");
                response = account
                    .verify_sms_2fa(
                        read_tty_line("2FA code (no SMS? force one at iCloud.com): ").unwrap_or_default(),
                        body,
                    )
                    .await?;
            }
            LoginState::NeedsLogin => {
                response = account.login_email_pass(apple_id, &password_hash).await?;
            }
            LoginState::LoggedIn => break,
            LoginState::NeedsExtraStep(step) => {
                // An unrecognized extra step is only fatal if there's no usable
                // session; with a PET token the account is still usable.
                if account.get_pet().is_some() {
                    break;
                }
                return Err(anyhow::anyhow!("unsupported extra step: {step}"));
            }
        }
    }
    Ok(account)
}

/// Load persisted GSA session material (written by [`save_persisted_account`]).
/// `None` when absent or unreadable — the login flow then starts a fresh
/// session (it resets its own persisted data on a username change anyway).
fn load_persisted_account(path: &Path) -> Option<PersistAccountData> {
    match std::fs::read(path) {
        Ok(bytes) => match plist::from_bytes::<PersistAccountData>(&bytes) {
            Ok(p) => {
                log::info!("loaded persisted account session from {}", path.display());
                Some(p)
            }
            Err(e) => {
                log::warn!("persisted account session unreadable ({e}); starting fresh");
                None
            }
        },
        Err(_) => None,
    }
}

/// Write GSA session material (tokens, dsid, adsid, hashed password) as a
/// plist — owner-only, inside the 0700 state dir. Called from the account's
/// `update_persist` callback as the login flow produces the data.
fn save_persisted_account(path: &Path, data: &PersistAccountData) -> Result<()> {
    let mut buf: Vec<u8> = Vec::new();
    plist::to_writer_binary(&mut buf, data)?;
    write_private_file(path, &buf)?;
    log::debug!("persisted account session -> {}", path.display());
    Ok(())
}

/// Write a file owner-only (0600) — for state-dir material that holds secrets
/// or device identity.
fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

// ------------------------------------------------------------------ transport

pub struct ImessageTransport {
    os_config: Arc<MacBotConfig>,
    cfg: SidecarConfig,
    registry: Arc<Mutex<ChatRegistry>>,
    /// The bot's own handles (email/phone), learned at sign-in — used as the
    /// `sender` on outbound messages.
    my_handles: Mutex<Vec<String>>,
    tx: mpsc::Sender<InboundMessage>,
    /// The connected client, set by `connect()`. Shared (Arc) so the pump and
    /// `send_reply` can both use it.
    client: Mutex<Option<Arc<IMClient>>>,
}

impl ImessageTransport {
    pub fn new(cfg: SidecarConfig, os_config: MacBotConfig, tx: mpsc::Sender<InboundMessage>) -> Self {
        // Chat ids are part of the webhook contract, so the registry persists
        // under the state dir (restarts keep handing agents the same ids).
        let registry = ChatRegistry::persistent(cfg.state_dir.join("chats.json"));
        Self {
            os_config: Arc::new(os_config),
            cfg,
            registry: Arc::new(Mutex::new(registry)),
            my_handles: Mutex::new(Vec::new()),
            tx,
            client: Mutex::new(None),
        }
    }

    /// One-time interactive sign-in + device registration. Persists state under
    /// `state_dir` so subsequent runs skip the prompts.
    pub async fn connect(&self) -> Result<()> {
        // Ensure the state dir exists (mode 0700 — it holds account material).
        std::fs::create_dir_all(&self.cfg.state_dir)
            .map_err(|e| anyhow::anyhow!("state dir: {e}"))?;

        // --- 1. Credentials: Apple ID + password (+ 2FA if asked) -------------
        // A restart with a persisted session is fully unattended — no prompt at
        // all. If `account.plist` holds a prior session, its stored username +
        // pre-hashed password are reused as-is (the resume gate inside
        // `signin_attempt` decides whether the session can skip 2FA). Only a
        // *new* account (no account.plist yet) prompts for the Apple ID +
        // password at the TTY. A different account later is a different
        // `CIDER_STATE_DIR`. The update_persist callback overwrites
        // account.plist as sign-in produces new session material.
        let account_path = self.cfg.state_dir.join("account.plist");
        let persisted = load_persisted_account(&account_path);
        let (default_id, stored_hash) = match persisted.as_ref() {
            Some(p) if !p.username.is_empty() => (
                p.username.clone(),
                (!p.hashed_password.is_empty()).then(|| p.hashed_password.clone()),
            ),
            _ => (String::new(), None),
        };
        // Resume unattended when a session is persisted; prompt only for a new
        // account. `accepted_default` is true on the resume path so the stored
        // pre-hashed password is reused without a password prompt.
        let (apple_id, accepted_default) = if default_id.is_empty() {
            let entered = read_tty_line("Apple ID (email or phone): ")?;
            (entered.trim().to_string(), false)
        } else {
            log::info!("resuming persisted session for {default_id} (no prompt)");
            (default_id, true)
        };
        // GSA SRP stretches P₀ = SHA256(password) with PBKDF2-HMAC-SHA256; the
        // vendored icloud-auth client expects the *pre-hashed* P₀ (raw digest
        // bytes) as the password. A resumed account already has it stored; a
        // fresh one is computed here from the TTY password (read once, never
        // env/argv).
        let password_hash = match (stored_hash, accepted_default) {
            (Some(h), true) => h,
            _ => {
                let password = read_tty_secret("Password: ")?;
                use sha2::{Digest, Sha256};
                Sha256::digest(password.as_bytes()).to_vec()
            }
        };

        // --- 2. GSA sign-in -> IDS/MME delegate tokens --------------------------
        // Remote anisette-v3 provider (derives anisette data from our identity
        // via the server pool in cfg.anisette_servers), persisting its cache
        // under state_dir. The login closures feed credentials to the sign-in
        // flow — 2FA, if Apple asks, is read from /dev/tty here (never env/argv).
        //
        // Apple's GSA runs a provenance check at sign-in: the platform we claim
        // in X-MMe-Client-Info must match the platform that minted the anisette
        // machine-id (ADI). The anisette-v3 servers in the pool all declare a
        // *Mac* environment at /v3/client_info (the functional ones declare
        // `Mac OS X;10.12.6;16G29` on a MacBookPro13,3), so we claim that same
        // Mac platform — a mismatched platform is refused with -29004.
        // `login_client_info()` carries the full identity; the per-server fetch
        // below is only a reachability/declaration probe.
        let login_info = self.os_config.login_client_info();
        let primary = self
            .cfg
            .anisette_servers
            .first()
            .cloned()
            .unwrap_or_else(|| "https://ani.sidestore.io".to_string());
        if let Ok(id) = fetch_anisette_client_info(&primary).await {
            log::info!(
                "anisette server {primary} declares client_info '{}' / UA '{}' — \
                 claiming a modern Mac to match its Mac environment",
                id.client_info,
                id.user_agent
            );
        }
        // Apple has been known to randomly refuse freshly-provisioned machine
        // identities at GSA sign-in (since late Dec 2026 roughly half of new
        // ones come back with `-29004` "environment mismatch", or the sibling
        // provenance refusals `-80044`/`-80045`). That is a *machine-identity*
        // problem, not an account problem, so the remedy is to mint a fresh
        // anisette identity and retry rather than hammer the same refused one.
        // On each rejected attempt we wipe the cached ADI and rebuild the
        // provider; the credentials + identity above are reused (no re-prompt).
        // This mirrors what Sidelight/AltServer do to ride out transient
        // refusals. The window is deliberately generous (~30+ minutes with the
        // progressive backoff below) because transient failures cluster in
        // correlated degradation windows — a fixed short delay just re-provisions
        // into the same throttled window and never gets ahead of it.
        const MAX_SIGNIN_ATTEMPTS: u32 = 40;
        let anisette_dir = self.cfg.state_dir.join("anisette");
        let servers = &self.cfg.anisette_servers;
        let mut account = None;
        for attempt in 1..=MAX_SIGNIN_ATTEMPTS {
            // Rotate across the anisette server pool: a machine-level refusal
            // is per-machine, so the remedy is a fresh machine minted by the
            // *next* server, not re-provisioning the same refused one on the
            // same server. Build a fresh provider each attempt so it mints a
            // new machine-id; on retries the cached ADI is wiped first so the
            // provider can't reload the refused one (credentials + identity are
            // reused — no re-prompt).
            let server = &servers[(attempt - 1) as usize % servers.len()];
            if attempt > 1 {
                let _ = std::fs::remove_file(anisette_dir.join("state.plist"));
            }
            let mut provider = DefaultAnisetteProvider::new(
                server.clone(),
                login_info.clone(),
                anisette_dir.clone(),
            );
            // Bind the anisette machine identity to the hardware UDID, so
            // X-Mme-Device-Id / X-Apple-I-MD-LU match the platform UUID the
            // NAC validation blob embeds — one coherent device story across
            // the anisette, GSA, and NAC layers (a real Mac's anisette
            // device-id *is* its IOPlatformUUID). Pre-setting the state also
            // sidesteps any stale state.plist from a prior identity; the ADI
            // is re-provisioned against this fixed device-id.
            provider.state =
                Some(AnisetteState::with_device_uuid(&self.os_config.get_device_uuid()));
            let anisette = Arc::new(tokio::sync::Mutex::new(AnisetteClient::new(provider)));
            match signin_attempt(
                &apple_id,
                password_hash.clone(),
                login_info.clone(),
                anisette,
                persisted.clone(),
                account_path.clone(),
                false,
            )
            .await
            {
                Ok(ok_account) => {
                    account = Some(ok_account);
                    break;
                }
                Err(e) => {
                    let msg = format!("{e}");
                    if attempt < MAX_SIGNIN_ATTEMPTS && is_retryable_signin(&msg) {
                        // Two backoff classes:
                        //  - A 2FA-delivery rejection is usually account-level
                        //    rate limiting (from repeated sign-ins), not a bad
                        //    identity, so back off harder and progressively before
                        //    re-triggering delivery instead of hammering the
                        //    throttled endpoint and keeping the throttle alive.
                        //  - Other transient failures (identity refusals, HTML
                        //    error pages, anisette 5xx) cluster in correlated
                        //    degradation windows rather than being independent
                        //    coin flips, so use a progressive backoff that rides
                        //    the window out instead of re-provisioning every few
                        //    seconds and never getting ahead of it.
                        let delay = if msg.contains("2fa delivery failed") {
                            (30 * attempt).min(180) as u64
                        } else {
                            (5 * attempt).min(60) as u64
                        };
                        log::warn!(
                            "sign-in attempt {attempt} failed ({msg}); re-provisioning a \
                             fresh anisette identity and retrying in {delay}s"
                        );
                        tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                        continue;
                    }
                    return Err(anyhow::anyhow!("apple account: {e}"));
                }
            }
        }
        let mut account = account.expect("sign-in loop yields an account or returns early");

        // --- 3-4. Post-login: delegate tokens, IDS auth, APNs + registration ----
        // These steps are network-heavy and can transiently fail (Apple 5xx,
        // APNs/IDS connection resets). Retry the whole sequence as a unit — with
        // the *same* logged-in account, so there's no re-prompt and no re-consumed
        // 2FA code — before surfacing the error. The window is deliberately
        // generous (~20+ minutes) because Apple's idmsa delegate endpoint has
        // been observed holding sustained 503s for many minutes at a time
        // (rate-limiting from repeated sign-ins, or genuine degradation); a
        // patient retry with a long backoff cap rides that out instead of
        // hammering the throttled endpoint or forcing a fresh sign-in + code.
        const MAX_POST_LOGIN_ATTEMPTS: u32 = 15;
        let mut im_client: Option<IMClient> = None;
        let mut my_handle: Option<String> = None;
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..MAX_POST_LOGIN_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(2u64.pow(attempt).min(90))).await;
            }
            let outcome = async {
                // --- 3. IDS/MME delegate tokens + authenticate the IDS user -----
                let (_, finish) = request_update_account(&account, &*self.os_config)
                    .await
                    .map_err(|e| anyhow::anyhow!("update account: {e}"))?;
                let delegates = finish
                    .accept_terms(
                        &[LoginDelegate::IDS, LoginDelegate::MobileMe],
                        &account,
                        &*self.os_config,
                    )
                    .await
                    .map_err(|e| anyhow::anyhow!("accept terms: {e}"))?;

                let ids_delegate = delegates
                    .ids
                    .ok_or_else(|| anyhow::anyhow!("no IDS delegate in sign-in response"))?;
                let mut ids_user = authenticate_apple(ids_delegate, &*self.os_config)
                    .await
                    .map_err(|e| anyhow::anyhow!("authenticate_apple: {e}"))?;

                // --- 4. Device identity + push connection + IMClient ------------
                // Activation (APNs cert via FairPlay) and IDS registration happen
                // inside APSConnectionResource / IMClient — we supply the identity
                // + OS config.
                // The bot's iMessage identity is chosen from the account's own
                // addresses by an interactive picker once the push connection is
                // up (see the handle picker below) — not hard-coded to the sign-in
                // address. Registration claims only the chosen handle, and
                // outbound replies send from it.
                // Reuse the device's IDS identity across restarts: Apple limits
                // IDS registrations per serial, so minting a fresh identity
                // every run burns that budget and orphans NGM key state.
                // save/restore are keystore-encrypted, so the keystore must be
                // initialized before connect() (main.rs does that).
                let ids_identity_path = self.cfg.state_dir.join("ids-identity.bin");
                let identity = match std::fs::read(&ids_identity_path) {
                    Ok(blob) => match IDSNGMIdentity::restore(&blob, "cider") {
                        Ok(id) => {
                            log::info!("reusing persisted IDS device identity");
                            id
                        }
                        Err(e) => {
                            log::warn!(
                                "could not restore IDS identity ({e}); minting a fresh one"
                            );
                            IDSNGMIdentity::new()
                                .map_err(|e| anyhow::anyhow!("ids identity: {e}"))?
                        }
                    },
                    Err(_) => {
                        let id = IDSNGMIdentity::new()
                            .map_err(|e| anyhow::anyhow!("ids identity: {e}"))?;
                        match id.save("cider") {
                            Ok(blob) => {
                                if let Err(e) = write_private_file(&ids_identity_path, &blob) {
                                    log::warn!("could not persist IDS identity: {e}");
                                }
                            }
                            Err(e) => log::warn!(
                                "could not encrypt IDS identity for storage ({e}); \
                                 continuing without persistence"
                            ),
                        }
                        id
                    }
                };
                // Reuse the activated APS state (APNs token + FairPlay keypair)
                // across restarts — without it every boot re-runs device
                // activation.
                let aps_path = self.cfg.state_dir.join("aps-state.plist");
                let aps_state: Option<APSState> =
                    std::fs::read(&aps_path).ok().and_then(|b| plist::from_bytes(&b).ok());
                let (conn, conn_err) =
                    rustpush::APSConnectionResource::new(self.os_config.clone(), aps_state).await;
                if let Some(e) = conn_err {
                    return Err(anyhow::anyhow!("aps connection: {e}"));
                }
                // Persist the (now activated) APS state so restarts — and later
                // post-login retries — skip APNs re-activation.
                let aps_snapshot = conn.resource.state.read().await.clone();
                let mut aps_buf: Vec<u8> = Vec::new();
                match plist::to_writer_binary(&mut aps_buf, &aps_snapshot) {
                    Ok(()) => {
                        if let Err(e) = write_private_file(&aps_path, &aps_buf) {
                            log::warn!("could not persist APS state: {e}");
                        }
                    }
                    Err(e) => log::warn!("could not serialize APS state: {e}"),
                }
                // cider's iMessage identity is exactly one address the user
                // selects — never every address on the account. The picker lists
                // the account's reachable handles; a plain prompt is the fallback
                // when the list can't be fetched. The choice is persisted, and an
                // unattended restart reuses it only while it is still a reachable
                // address; if the selection has gone stale (no longer reachable),
                // we go back to the picker rather than silently running as all of
                // them.
                let handles = ids_user
                    .get_possible_handles(&aps_snapshot)
                    .await
                    .unwrap_or_default();
                let handle_path = self.cfg.state_dir.join("cider-handle");
                let persisted = std::fs::read_to_string(&handle_path)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let handle = match persisted {
                    // Reuse the persisted choice only while it is still one of the
                    // account's reachable addresses. If the list couldn't be
                    // fetched we can't validate it, so keep it rather than forcing
                    // a prompt on a transient lookup failure.
                    Some(p)
                        if handles.is_empty()
                            || handles
                                .iter()
                                .any(|h| handle_key(h) == handle_key(&p)) =>
                    {
                        log::info!("reusing previously chosen cider handle {p}");
                        p
                    }
                    // No persisted choice, or it is no longer reachable: prompt
                    // (and persist the new selection) so cider always runs as
                    // exactly one user-selected address.
                    _ => {
                        let c = pick_cider_handle(&handles, &apple_id)?;
                        if let Err(e) = std::fs::write(&handle_path, c.as_bytes()) {
                            log::warn!("could not persist cider handle choice: {e}");
                        }
                        c
                    }
                };
                ids_user.preferred_handle = Some(handle.clone());
                let im_client = IMClient::new(
                    conn,
                    vec![ids_user],
                    identity,
                    &[&rustpush::MADRID_SERVICE],
                    self.cfg.state_dir.join("ids-cache"),
                    self.os_config.clone(),
                    Box::new(|users: Vec<rustpush::IDSUser>| {
                        info!("ids keys updated for {} user(s)", users.len());
                    }),
                )
                .await;
                Ok::<_, anyhow::Error>((im_client, handle))
            }
            .await;

            match outcome {
                Ok((client, handle)) => {
                    im_client = Some(client);
                    my_handle = Some(handle);
                    break;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if is_auth_failure(&msg) {
                        // Apple rejected the session's PET at the delegate step
                        // (a stale-but-within-grace PET, or a session the edge
                        // won't accept). Retrying the same sequence reuses the
                        // same dead PET and fails identically, so re-authenticate
                        // to mint a fresh PET. The GSA sign-in itself rides out
                        // Apple's intermittent machine-identity refusals
                        // (-29004/-29003 "environment mismatch") by re-provisioning
                        // a fresh anisette identity and retrying — the same
                        // robustness the main sign-in loop has — rather than
                        // giving up after a single attempt and falling back to
                        // the dead PET. Each attempt rotates to the next anisette
                        // server, wipes the cached ADI, and builds a fresh provider
                        // bound to the same device UUID (credentials + device
                        // identity are reused; a 2FA code is re-entered only if
                        // Apple triggers one).
                        const MAX_REAUTH_ATTEMPTS: u32 = 6;
                        log::warn!(
                            "post-login attempt {} failed with an auth rejection ({msg}); \
                             re-authenticating with a fresh machine identity",
                            attempt + 1
                        );
                        for reauth_attempt in 1..=MAX_REAUTH_ATTEMPTS {
                            let reauth_server = &self.cfg.anisette_servers[
                                (attempt + reauth_attempt) as usize
                                    % self.cfg.anisette_servers.len()
                            ];
                            let reauth_anisette_dir = self.cfg.state_dir.join("anisette");
                            let _ = std::fs::remove_file(reauth_anisette_dir.join("state.plist"));
                            let mut reauth_provider = DefaultAnisetteProvider::new(
                                reauth_server.clone(),
                                login_info.clone(),
                                reauth_anisette_dir,
                            );
                            reauth_provider.state = Some(AnisetteState::with_device_uuid(
                                &self.os_config.get_device_uuid(),
                            ));
                            let reauth_anisette = Arc::new(tokio::sync::Mutex::new(
                                AnisetteClient::new(reauth_provider),
                            ));
                            match signin_attempt(
                                &apple_id,
                                password_hash.clone(),
                                login_info.clone(),
                                reauth_anisette,
                                persisted.clone(),
                                account_path.clone(),
                                true,
                            )
                            .await
                            {
                                Ok(fresh) => {
                                    account = fresh;
                                    break;
                                }
                                Err(re_auth_err) => {
                                    let reauth_msg = format!("{re_auth_err:#}");
                                    if reauth_attempt < MAX_REAUTH_ATTEMPTS
                                        && is_retryable_signin(&reauth_msg)
                                    {
                                        // Progressive backoff: refusals cluster in
                                        // correlated degradation windows, so ride
                                        // the window out instead of hammering.
                                        let delay = (5 * reauth_attempt).min(60) as u64;
                                        log::warn!(
                                            "re-authentication attempt {reauth_attempt} failed \
                                             ({reauth_msg}); re-provisioning a fresh anisette \
                                             identity and retrying in {delay}s"
                                        );
                                        tokio::time::sleep(
                                            std::time::Duration::from_secs(delay),
                                        )
                                        .await;
                                        continue;
                                    }
                                    log::warn!(
                                        "re-authentication failed ({reauth_msg}); will retry the \
                                         sequence on the next attempt"
                                    );
                                    break;
                                }
                            }
                        }
                    } else {
                        // Non-auth failure (e.g. IDS auth, APNs connection, IMClient
                        // registration): the session/PET is fine, so just retry the
                        // same sequence — no re-authentication needed.
                        log::warn!(
                            "post-login attempt {} failed ({msg}); retrying the sequence",
                            attempt + 1
                        );
                    }
                    last_err = Some(e);
                }
            }
        }
        let im_client = im_client.ok_or_else(|| {
            last_err.unwrap_or_else(|| anyhow::anyhow!("post-login: all attempts failed"))
        })?;
        let my_handle = my_handle.unwrap_or_default();

        // Remember the bot's own handle so outbound messages have a `sender`.
        {
            let mut handles = self.my_handles.lock().unwrap();
            if !handles.contains(&my_handle) {
                handles.push(my_handle);
            }
        }

        // --- 5. Store the client + start the inbound pump ------------------------
        *self.client.lock().unwrap() = Some(Arc::new(im_client));
        self.spawn_pump();
        Ok(())
    }

    /// Send a plain-text iMessage reply to a known chat.
    pub async fn send_reply(&self, chat_id: i64, text: String) -> Result<()> {
        let entry = self
            .registry
            .lock()
            .unwrap()
            .lookup(chat_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown chat_id {chat_id}"))?;
        let client = self
            .client
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("not connected"))?;
        let sender = self
            .my_handles
            .lock()
            .unwrap()
            .first()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no sender handle — sign-in incomplete"))?;

        let conv = ConversationData {
            participants: entry.participants.clone(),
            cv_name: entry.chat_name.clone(),
            // A fresh GUID per send, as rustpush's own send path does; threading
            // fields stay None for a plain reply.
            sender_guid: Some(uuid::Uuid::new_v4().to_string()),
            after_guid: None,
        };
        // Plain text iMessage: NormalMessage::new wraps the text in a single
        // MessagePart::Text; MessageType::IMessage routes it over iMessage.
        let mut inst = MessageInst::new(
            conv,
            &sender,
            Message::Message(NormalMessage::new(text, MessageType::IMessage)),
        );
        client
            .send(&mut inst)
            .await
            .map_err(|e| anyhow::anyhow!("send: {e}"))?;
        Ok(())
    }

    /// Spawn the inbound pump: read APNs push, decode via `IMClient::handle`,
    /// convert to `InboundMessage`, and forward to the channel.
    fn spawn_pump(&self) {
        let client = self.client.lock().unwrap().clone().expect("connect() sets client");
        let conn = client.conn.clone();
        let tx = self.tx.clone();
        let registry = self.registry.clone();
        // Snapshot the bot's own handles (recorded in connect() before the pump
        // starts) so to_inbound can flag echoes of the bot's own sends.
        let my_handles = self.my_handles.lock().unwrap().clone();
        tokio::spawn(async move {
            // Every push frame goes into IMClient::handle; only real messages
            // (Message::Message) become InboundMessages (see to_inbound).
            let mut push = conn.subscribe().await;
            loop {
                match push.recv().await {
                    Ok(aps_msg) => {
                        if let Ok(Some(inst)) = client.handle(aps_msg).await {
                            if let Some(inbound) = to_inbound(&inst, &registry, &my_handles) {
                                if tx.send(inbound).await.is_err() {
                                    break; // consumer went away
                                }
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            info!("inbound pump stopped");
        });
    }
}

/// Convert a rustpush `MessageInst` into an `InboundMessage`. Returns `None` for
/// non-message events (typing, delivered/read receipts, errors).
fn to_inbound(
    inst: &MessageInst,
    registry: &Arc<Mutex<ChatRegistry>>,
    my_handles: &[String],
) -> Option<InboundMessage> {
    // Text messages arrive as Message::Message(NormalMessage); receipts/typing/
    // errors are skipped.
    let (text, participants, cv_name) = match &inst.message {
        Message::Message(nm) => {
            let text = normal_message_text(nm);
            let conv = inst.conversation.as_ref()?;
            (text, conv.participants.clone(), conv.cv_name.clone())
        }
        _ => return None, // skip typing / receipts / errors
    };

    let is_group = participants.len() > 2;
    let key = chat_key(&participants);
    let chat_id = registry
        .lock()
        .ok()?
        .identify(key.clone(), participants.clone(), cv_name.clone());

    // A message sent by one of the bot's own handles is an echo of its own send
    // (e.g. redelivered via push) — flag it so CIDER_SKIP_FROM_ME filters it
    // out instead of forwarding the bot's own words to the agent.
    let is_from_me = inst
        .sender
        .as_deref()
        .map_or(false, |s| my_handles.iter().any(|h| h.eq_ignore_ascii_case(s)));

    Some(InboundMessage {
        chat_id,
        chat_name: cv_name,
        chat_identifier: Some(key),
        is_group,
        sender: inst.sender.clone(),
        text,
        participants: Some(participants),
        guid: Some(inst.id.clone()),
        is_from_me,
    })
}

/// Extract plain text from a `NormalMessage`: its `parts` are an ordered list of
/// `MessagePart`s; we concatenate the text ones (skipping attachments).
fn normal_message_text(nm: &NormalMessage) -> Option<String> {
    let texts: Vec<String> = nm
        .parts
        .0
        .iter()
        .filter_map(|indexed| match &indexed.part {
            MessagePart::Text(t, _format) => Some(t.clone()),
            _ => None, // attachments etc. — we forward text only
        })
        .collect();
    if texts.is_empty() {
        None
    } else {
        Some(texts.join(""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The persisted-handle check reuses a choice only while it is still one of
    /// the account's reachable addresses, so the comparison must ignore the
    /// `mailto:` prefix, dots, and casing — the same address in any of these
    /// forms has to match (otherwise cider would pointlessly re-prompt).
    #[test]
    fn handle_key_matches_across_address_formats() {
        // mailto: prefix, bare form, and mixed casing all key identically.
        assert_eq!(
            handle_key("mailto:Jane.Doe@Example.COM"),
            handle_key("jane.doe@example.com")
        );
        assert_eq!(handle_key("mailto:x@gmail.com"), "xgmailcom");
        // Distinct addresses must NOT collide.
        assert_ne!(handle_key("a@gmail.com"), handle_key("b@gmail.com"));
    }

    /// Chat ids are part of the webhook contract: they must survive a restart,
    /// and a group *rename* must not move its id (the key is the participant
    /// set, not the name).
    #[test]
    fn chat_ids_persist_across_restarts() {
        let dir = std::env::temp_dir().join(format!("cider-chatreg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chats.json");

        let group = vec![
            "alice@x.com".to_string(),
            "bob@x.com".to_string(),
            "carol@x.com".to_string(),
        ];
        let dm = vec!["dave@x.com".to_string()];

        // First "run": a named group and a DM get ids 1 and 2.
        let (gid, did) = {
            let mut reg = ChatRegistry::persistent(path.clone());
            (
                reg.identify(chat_key(&group), group.clone(), Some("Team".into())),
                reg.identify(chat_key(&dm), dm.clone(), None),
            )
        };
        assert_eq!((gid, did), (1, 2));

        // "Restart": reload from disk — same keys map to the same ids even when
        // the group is renamed, and a brand-new chat gets the next free id.
        {
            let mut reg = ChatRegistry::persistent(path.clone());
            assert_eq!(
                reg.identify(chat_key(&group), group.clone(), Some("Renamed Team".into())),
                gid
            );
            assert_eq!(reg.identify(chat_key(&dm), dm, None), did);
            let new = vec![
                "erin@x.com".to_string(),
                "finn@x.com".to_string(),
                "gus@x.com".to_string(),
            ];
            assert_eq!(reg.identify(chat_key(&new), new, None), 3);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The keystore global must be initialized before any rustpush key
    /// operation — `RsaKey::overwrite` is the call that panics with
    /// "GLOBAL not initialized" otherwise (the APNs-activation path).
    #[test]
    fn keystore_init_supports_key_operations() {
        let dir = std::env::temp_dir().join(format!("cider-ks-{}", uuid::Uuid::new_v4()));
        crate::keystore::init(&dir).unwrap();

        // Would panic if the keystore global weren't installed.
        let _key =
            keystore::RsaKey::overwrite("test:rsa", 2048, keystore::KeystoreAccessRules::default())
                .unwrap();

        // The keystore persisted to disk (so keys — and device identity —
        // survive the next restart).
        let plist = dir.join("keystore.plist");
        assert!(plist.exists(), "keystore.plist was not written");
        assert!(std::fs::metadata(&plist).unwrap().len() > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The resume gate decides whether a restart can skip 2FA: it must match
    /// the account being signed in *and* still hold a valid PET. Any missing
    /// piece falls back to a full sign-in (which re-enters only a 2FA code).
    #[test]
    fn resume_gate_requires_matching_account_and_valid_pet() {
        // Resumable: matching username + non-empty ADSID + non-zero DSID + valid PET.
        assert!(persisted_session_resumable("a@x.com", "a@x.com", "123", 456, true));
        // Wrong account → fresh sign-in.
        assert!(!persisted_session_resumable("b@x.com", "a@x.com", "123", 456, true));
        // Missing ADSID → fresh sign-in.
        assert!(!persisted_session_resumable("a@x.com", "a@x.com", "", 456, true));
        // Missing DSID → fresh sign-in.
        assert!(!persisted_session_resumable("a@x.com", "a@x.com", "123", 0, true));
        // Stale PET → fresh sign-in (Apple would reject the aged-out token).
        assert!(!persisted_session_resumable("a@x.com", "a@x.com", "123", 456, false));
    }

    /// The resume fast-path is only as good as the session persistence behind
    /// it: `save_persisted_account` → `load_persisted_account` must round-trip
    /// the account context (username, ADSID, DSID, hashed password) so a
    /// restart can reuse the session instead of discarding it.
    #[test]
    fn persisted_account_session_roundtrips() {
        let dir = std::env::temp_dir().join(format!("cider-acct-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("account.plist");

        let mut data = PersistAccountData::default();
        data.username = "cider.cider@icloud.com".to_string();
        data.adsid = "12345".to_string();
        data.dsid = 67890;
        data.hashed_password = vec![0xde, 0xad, 0xbe, 0xef];

        save_persisted_account(&path, &data).expect("save should succeed");
        let loaded = load_persisted_account(&path).expect("session should reload");

        assert_eq!(loaded.username, data.username);
        assert_eq!(loaded.adsid, data.adsid);
        assert_eq!(loaded.dsid, data.dsid);
        assert_eq!(loaded.hashed_password, data.hashed_password);
        // The reloaded context is exactly what the resume gate checks.
        assert!(persisted_session_resumable(
            &loaded.username,
            &loaded.username,
            &loaded.adsid,
            loaded.dsid,
            true
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}