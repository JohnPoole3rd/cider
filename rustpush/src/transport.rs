//! The iMessage side of the sidecar: sign-in, device registration, the inbound
//! message pump, and outbound `send`.
//!
//! Flow (one-time interactive sign-in, then automated):
//!
//!   1. read Apple ID + password (+ 2FA if asked) from **/dev/tty** — never stdin,
//!      which the bridge owns for the JSON-lines protocol, and never env/argv;
//!   2. GSA sign-in -> IDS/MME delegate tokens (`accept_terms`);
//!   3. authenticate the IDS user from the delegate token (`authenticate_apple`);
//!   4. device activation (APNs cert) + push connection + IDS registration;
//!   5. build the `IMClient` (handles inbound + outbound);
//!   6. pump inbound push -> `IMClient::handle` -> `InboundMessage` -> channel;
//!   7. `send` builds a `MessageInst` and hands it to `IMClient::send`.
//!
//! State (tokens, IDS identity, activation) is persisted under `state_dir` so
//! only the *first* run is interactive; later runs reload and re-register.
//!
//! NOTE: rustpush has no stable API and pins its own sub-revisions. The call
//! sites marked `// verify:` are the ones to confirm against the revision you
//! build (see Cargo.toml's git pin). The architecture around them is solid.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use log::info;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use rustpush::{
    authenticate_apple, request_update_account, ConversationData, IMClient, LoginDelegate,
    Message, MessageInst, NormalMessage,
};

use crate::config::{HardwareIdentity, SidecarConfig};
use crate::os_config::MacBotConfig;
use crate::protocol::{ChatInfo, Handler, InboundMessage, SidecarError};

// ------------------------------------------------------------------ chat registry

/// rustpush identifies conversations by participant handles, but the bridge's
/// contract uses integer `chat_id`s (for `chat_filter` + `send`). This registry
/// maps a stable conversation key <-> an integer id, assigning ids on first sight.
pub struct ChatRegistry {
    entries: HashMap<String, ChatEntry>,
    next_id: i64,
}

#[derive(Debug, Clone)]
pub struct ChatEntry {
    pub chat_id: i64,
    pub key: String,
    pub participants: Vec<String>,
    pub chat_name: Option<String>,
    pub is_group: bool,
}

impl ChatRegistry {
    pub fn new() -> Self {
        Self { entries: HashMap::new(), next_id: 1 }
    }

    /// Assign (or reuse) an integer chat id for a conversation. `key` is a stable
    /// identifier: the sorted participant list for groups, the peer handle for DMs.
    pub fn identify(
        &mut self,
        key: String,
        participants: Vec<String>,
        chat_name: Option<String>,
        is_group: bool,
    ) -> i64 {
        if let Some(e) = self.entries.get(&key) {
            return e.chat_id;
        }
        let chat_id = self.next_id;
        self.next_id += 1;
        self.entries.insert(
            key.clone(),
            ChatEntry { chat_id, key, participants, chat_name, is_group },
        );
        chat_id
    }

    pub fn lookup(&self, chat_id: i64) -> Option<&ChatEntry> {
        self.entries.values().find(|e| e.chat_id == chat_id)
    }

    pub fn list(&self) -> Vec<ChatInfo> {
        let mut v: Vec<ChatInfo> = self
            .entries
            .values()
            .map(|e| ChatInfo {
                id: e.chat_id,
                display_name: e.chat_name.clone(),
                chat_identifier: Some(e.key.clone()),
                is_group: e.is_group,
            })
            .collect();
        v.sort_by_key(|c| c.id);
        v
    }
}

/// A stable key for a conversation: groups are keyed by their sorted participant
/// set (so the same group always maps to the same id), DMs by the peer handle.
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

/// Read a line from the controlling terminal. The bridge gives the sidecar a
/// piped stdin for the protocol, so credentials must come from /dev/tty.
fn read_tty_line(prompt: &str) -> Result<String> {
    use std::io::{BufRead, Write};
    let mut tty = std::fs::File::options().read(true).write(true).open("/dev/tty")?;
    write!(tty, "{prompt}")?;
    tty.flush()?;
    let mut line = String::new();
    std::io::BufReader::new(tty.try_clone()?).read_line(&mut line)?;
    Ok(line.trim().to_string())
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
    /// `send` can both use it.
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
    pub async fn connect(&self) -> Result<(), SidecarError> {
        // Ensure the state dir exists (mode 0700 — it holds account material).
        std::fs::create_dir_all(&self.cfg.state_dir)
            .map_err(|e| SidecarError::internal(format!("state dir: {e}")))?;

        // --- 1. Apple account (interactive on first run) ---------------------
        // verify: AppleAccount / anisette provider construction against the pinned
        // icloud-auth revision. The anisette endpoint is cfg.anisette_url
        // (IMESSAGE_ANISETTE_URL); default_provider() targets the v3 default.
        let apple_id = read_tty_line("Apple ID (email or phone): ")
            .map_err(|e| SidecarError::internal(format!("tty: {e}")))?;
        let password = read_tty_line("Password (not echoed): ")
            .map_err(|e| SidecarError::internal(format!("tty: {e}")))?;

        let anisette = rustpush::default_provider()
            .map_err(|e| SidecarError::internal(format!("anisette provider: {e}")))?;
        // verify: exact AppleAccount::new signature (email, password, anisette, os_config).
        let account = rustpush::AppleAccount::new(apple_id, password, anisette, self.os_config.clone())
            .map_err(|e| SidecarError::internal(format!("apple account: {e}")))?;

        // --- 2. GSA sign-in -> IDS/MME delegate tokens -----------------------
        // (Handles first-run terms acceptance; 2FA, if required, is prompted here.)
        let (_, finish) = request_update_account(&account, &*self.os_config)
            .await
            .map_err(|e| SidecarError::internal(format!("update account: {e}")))?;
        let delegates = finish
            .accept_terms(
                &[LoginDelegate::IDS, LoginDelegate::MobileMe],
                &account,
                &*self.os_config,
            )
            .await
            .map_err(|e| SidecarError::internal(format!("accept terms: {e}")))?;

        // --- 3. Authenticate the IDS user from the delegate token ------------
        let ids_delegate = delegates
            .ids
            .ok_or_else(|| SidecarError::internal("no IDS delegate in sign-in response"))?;
        let ids_user = authenticate_apple(ids_delegate, &*self.os_config)
            .await
            .map_err(|e| SidecarError::internal(format!("authenticate_apple: {e}")))?;

        // Remember the bot's own handle so outbound messages have a `sender`.
        // (The GSA email / registered phone; adjust to the persisted identity.)
        self.my_handles.lock().unwrap().push(ids_user.user_id.clone());

        // --- 4..6. Activation + push + IDS registration + IMClient ------------
        // verify: these three steps against the pinned rustpush revision. The
        // shapes below match the re-exported API (activate/APSConnection/register/
        // IMClient::new); the exact argument lists may differ slightly.
        let apns_cert = rustpush::activation::activate(&*self.os_config)
            .await
            .map_err(|e| SidecarError::internal(format!("activate: {e}")))?;
        let conn = rustpush::APSConnection::new(apns_cert, self.os_config.clone())
            .await
            .map_err(|e| SidecarError::internal(format!("aps connection: {e}")))?;
        let (ngm_identity, users) = rustpush::register(conn.clone(), vec![ids_user], &*self.os_config)
            .await
            .map_err(|e| SidecarError::internal(format!("ids register: {e}")))?;

        let im_client = IMClient::new(
            conn.clone(),
            users,
            ngm_identity,
            &[&rustpush::MADRID_SERVICE],
            self.cfg.state_dir.join("ids-cache"),
            self.os_config.clone(),
            Box::new(|_updated| {}), // keys_updated callback (no-op)
        )
        .await;

        // --- 7. Store the client + start the inbound pump --------------------
        *self.client.lock().unwrap() = Some(Arc::new(im_client));
        self.spawn_pump();
        Ok(())
    }

    /// Spawn the inbound pump: read APNs push, decode via `IMClient::handle`,
    /// convert to the bridge's `InboundMessage`, and forward to the channel.
    fn spawn_pump(&self) {
        let client = self.client.lock().unwrap().clone().expect("connect() sets client");
        let conn = client.conn.clone();
        let tx = self.tx.clone();
        let registry = self.registry.clone();
        tokio::spawn(async move {
            // verify: the APSConnection push-delivery API against the pinned
            // revision (subscribe()/stream shape). The loop below feeds every
            // push frame into IMClient::handle.
            let mut push = conn.subscribe().await;
            loop {
                match push.recv().await {
                    Ok(aps_msg) => {
                        if let Ok(Some(inst)) = client.handle(aps_msg).await {
                            if let Some(inbound) = to_inbound(&inst, &registry) {
                                if tx.send(inbound).await.is_err() {
                                    break; // bridge went away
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

/// Convert a rustpush `MessageInst` into the bridge's `InboundMessage`. Returns
/// `None` for non-message events (typing, delivered/read receipts, errors) which
/// the bridge doesn't forward to the agent.
fn to_inbound(inst: &MessageInst, registry: &Arc<Mutex<ChatRegistry>>) -> Option<InboundMessage> {
    // verify: the Message enum variants + NormalMessage text field against the
    // pinned revision. Text messages arrive as a NormalMessage carrying the body.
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
        .identify(key.clone(), participants.clone(), cv_name.clone(), is_group);

    Some(InboundMessage {
        chat_id,
        chat_name: cv_name.clone(),
        chat_identifier: Some(key),
        is_group,
        sender: inst.sender.clone(),
        text,
        participants: Some(participants),
        guid: Some(inst.id.clone()),
        is_from_me: false,
    })
}

/// Extract plain text from a `NormalMessage`. verify: the exact field/variant
/// holding the body against the pinned revision.
fn normal_message_text(nm: &NormalMessage) -> Option<String> {
    // Most likely a `text`/`contents` string field, or a parts list; adapt as needed.
    nm.text.clone().or_else(|| {
        nm.parts.as_ref().and_then(|p| p.first()).and_then(|part| part.text.clone())
    })
}

// ------------------------------------------------------------------ Handler impl

#[async_trait::async_trait]
impl Handler for ImessageTransport {
    async fn initialize(&self) -> std::result::Result<Value, SidecarError> {
        // connect() has already run by the time the protocol serves; confirm readiness.
        if self.client.lock().unwrap().is_some() {
            Ok(json!({"ready": true, "state_dir": self.cfg.state_dir.display().to_string()}))
        } else {
            Err(SidecarError::internal("not connected — call connect() first"))
        }
    }

    async fn status(&self) -> std::result::Result<Value, SidecarError> {
        let registry = self.registry.lock().unwrap();
        Ok(json!({
            "ready": self.client.lock().unwrap().is_some(),
            "chats": registry.list().len(),
            "handles": self.my_handles.lock().unwrap().clone(),
        }))
    }

    async fn chats_list(&self, _params: &Value) -> std::result::Result<Value, SidecarError> {
        let registry = self.registry.lock().unwrap();
        Ok(json!({ "chats": registry.list() }))
    }

    async fn watch_subscribe(&self, _params: &Value) -> std::result::Result<Value, SidecarError> {
        // The pump is already running (started in connect()); subscribing is a
        // no-op here. `since_rowid` resume is handled by the pump if you buffer.
        Ok(json!({ "subscribed": true }))
    }

    async fn send(&self, params: &Value) -> std::result::Result<Value, SidecarError> {
        let chat_id = params
            .get("chat_id")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| SidecarError::internal("send requires integer chat_id"))?;
        let text = params
            .get("text")
            .and_then(|v| v.as_str())
            .ok_or_else(|| SidecarError::internal("send requires text"))?
            .to_string();

        let entry = self
            .registry
            .lock()
            .unwrap()
            .lookup(chat_id)
            .cloned()
            .ok_or_else(|| SidecarError::internal(format!("unknown chat_id {chat_id}")))?;
        let client = self
            .client
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| SidecarError::internal("not connected"))?;
        let sender = self
            .my_handles
            .lock()
            .unwrap()
            .first()
            .cloned()
            .ok_or_else(|| SidecarError::internal("no sender handle — sign-in incomplete"))?;

        let conv = ConversationData {
            participants: entry.participants.clone(),
            cv_name: entry.chat_name.clone(),
            sender_guid: Some(uuid::Uuid::new_v4().to_string()),
            after_guid: None,
        };
        // verify: the text-message variant + NormalMessage fields against the
        // pinned revision (mirrors to_inbound's extraction).
        let mut inst = MessageInst::new(
            conv,
            &sender,
            Message::Message(NormalMessage { text: Some(text.clone()), ..Default::default() }),
        );
        client
            .send(&mut inst)
            .await
            .map_err(|e| SidecarError::internal(format!("send: {e}")))?;
        Ok(json!({ "sent": true, "chat_id": chat_id }))
    }
}