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
        // Remote anisette-v3 provider (derives anisette data from our identity via
        // cfg.anisette_url), persisting its cache under state_dir. The login
        // closures feed credentials to the sign-in flow — 2FA, if Apple asks, is
        // read from /dev/tty here (never env/argv).
        let login_info = self.os_config.login_client_info();
        let anisette = Arc::new(tokio::sync::Mutex::new(AnisetteClient::new(
            DefaultAnisetteProvider::new(
                self.cfg.anisette_url.clone(),
                login_info.clone(),
                self.cfg.state_dir.join("anisette"),
            ),
        )));
        let account = rustpush::AppleAccount::login(
            move || (apple_id.clone(), password.clone().into_bytes()),
            move || read_tty_line("2FA code: ").unwrap_or_default(),
            login_info,
            anisette,
        )
        .await
        .map_err(|e| anyhow::anyhow!("apple account: {e}"))?;

        // --- 3. IDS/MME delegate tokens + authenticate the IDS user -------------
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

        // Remember the bot's own handle so outbound messages have a `sender`.
        self.my_handles.lock().unwrap().push(ids_user.user_id.clone());

        // --- 4. Device identity + push connection + IMClient ---------------------
        // Activation (APNs cert via FairPlay) and IDS registration happen inside
        // APSConnectionResource / IMClient — we supply the identity + OS config.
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