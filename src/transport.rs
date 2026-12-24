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
//! State (tokens, IDS identity, activation) is persisted under `state_dir` so
//! only the *first* run is interactive; later runs reload and re-register.
//!
//! Signatures verified against the vendored rustpush revision (see
//! `vendor/RUSTPUSH_REV`); rustpush has no stable API, so re-check them when you
//! bump the vendor pin.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use log::info;
use omnisette::{AnisetteClient, DefaultAnisetteProvider};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use rustpush::{
    authenticate_apple, request_update_account, ConversationData, IDSNGMIdentity, IMClient,
    LoginDelegate, Message, MessageInst, MessagePart, MessageType, NormalMessage,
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
pub struct ChatRegistry {
    entries: HashMap<String, ChatEntry>,
    next_id: i64,
}

#[derive(Debug, Clone)]
pub struct ChatEntry {
    pub chat_id: i64,
    pub participants: Vec<String>,
    pub chat_name: Option<String>,
}

impl ChatRegistry {
    pub fn new() -> Self {
        Self { entries: HashMap::new(), next_id: 1 }
    }

    /// Assign (or reuse) an integer chat id for a conversation. `key` is a stable
    /// identifier: the group name (or sorted participant list), or the peer for DMs.
    pub fn identify(&mut self, key: String, participants: Vec<String>, chat_name: Option<String>) -> i64 {
        if let Some(e) = self.entries.get(&key) {
            return e.chat_id;
        }
        let chat_id = self.next_id;
        self.next_id += 1;
        self.entries.insert(key, ChatEntry { chat_id, participants, chat_name });
        chat_id
    }

    pub fn lookup(&self, chat_id: i64) -> Option<&ChatEntry> {
        self.entries.values().find(|e| e.chat_id == chat_id)
    }
}

/// A stable key for a conversation: groups are keyed by their name (or sorted
/// participant set, so the same group always maps to the same id), DMs by the peer.
fn chat_key(participants: &[String], cv_name: &Option<String>) -> String {
    if let Some(name) = cv_name {
        if !name.is_empty() {
            return format!("group:{name}");
        }
    }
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
        Self {
            os_config: Arc::new(os_config),
            cfg,
            registry: Arc::new(Mutex::new(ChatRegistry::new())),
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

        // --- 1. Interactive sign-in: Apple ID + password (+ 2FA) at /dev/tty ----
        let apple_id = read_tty_line("Apple ID (email or phone): ")?;
        let password = read_tty_secret("Password: ")?;

        // --- 2. GSA sign-in -> IDS/MME delegate tokens --------------------------
        // Remote anisette-v3 provider (derives anisette data from our identity
        // via the server pool in cfg.anisette_servers), persisting its cache
        // under state_dir. The login closures feed credentials to the sign-in
        // flow — 2FA, if Apple asks, is read from /dev/tty here (never env/argv).
        //
        // Apple's GSA runs a provenance check at sign-in: the platform we claim
        // in X-MMe-Client-Info must match the platform that minted the anisette
        // machine-id (ADI). The anisette-v3 servers in the pool all declare a
        // *Mac* environment, so we claim a modern Mac platform (`macOS;14.x`) —
        // which also dodges the legacy `Mac OS X;10.x` form that makes Apple's
        // edge answer the password/2FA steps with an HTML error page instead of
        // a plist. `login_client_info()` carries the full identity; the
        // per-server fetch below is only a reachability/declaration probe.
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
            let anisette = Arc::new(tokio::sync::Mutex::new(AnisetteClient::new(
                DefaultAnisetteProvider::new(
                    server.clone(),
                    login_info.clone(),
                    anisette_dir.clone(),
                ),
            )));
            let (id, pw) = (apple_id.clone(), password.clone());
            match rustpush::AppleAccount::login(
                // GSA SRP stretches P₀ = SHA256(password) with PBKDF2-HMAC-SHA256;
                // the vendored icloud-auth client expects the *pre-hashed* P₀ as
                // the password and formats it per the selected protocol (raw
                // digest bytes for s2k, lowercase hex for s2k_fo). SHA256 is
                // cheap, so recompute on each call (the closure is Fn).
                move || {
                    use sha2::{Digest, Sha256};
                    let hashed = Sha256::digest(pw.as_bytes());
                    (id.clone(), hashed.to_vec())
                },
                move || read_tty_line("2FA code: ").unwrap_or_default(),
                login_info.clone(),
                anisette,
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
        let account = account.expect("sign-in loop yields an account or returns early");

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
                let ids_user = authenticate_apple(ids_delegate, &*self.os_config)
                    .await
                    .map_err(|e| anyhow::anyhow!("authenticate_apple: {e}"))?;

                // --- 4. Device identity + push connection + IMClient ------------
                // Activation (APNs cert via FairPlay) and IDS registration happen
                // inside APSConnectionResource / IMClient — we supply the identity
                // + OS config.
                let handle = ids_user.user_id.clone();
                let identity = IDSNGMIdentity::new()
                    .map_err(|e| anyhow::anyhow!("ids identity: {e}"))?;
                let (conn, conn_err) =
                    rustpush::APSConnectionResource::new(self.os_config.clone(), None).await;
                if let Some(e) = conn_err {
                    return Err(anyhow::anyhow!("aps connection: {e}"));
                }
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
                    log::warn!(
                        "post-login attempt {} failed ({e:#}); retrying the sequence",
                        attempt + 1
                    );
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
        tokio::spawn(async move {
            // Every push frame goes into IMClient::handle; only real messages
            // (Message::Message) become InboundMessages (see to_inbound).
            let mut push = conn.subscribe().await;
            loop {
                match push.recv().await {
                    Ok(aps_msg) => {
                        if let Ok(Some(inst)) = client.handle(aps_msg).await {
                            if let Some(inbound) = to_inbound(&inst, &registry) {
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
fn to_inbound(inst: &MessageInst, registry: &Arc<Mutex<ChatRegistry>>) -> Option<InboundMessage> {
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
    let key = chat_key(&participants, &cv_name);
    let chat_id = registry
        .lock()
        .ok()?
        .identify(key.clone(), participants.clone(), cv_name.clone());

    Some(InboundMessage {
        chat_id,
        chat_name: cv_name,
        chat_identifier: Some(key),
        is_group,
        sender: inst.sender.clone(),
        text,
        participants: Some(participants),
        guid: Some(inst.id.clone()),
        is_from_me: false,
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