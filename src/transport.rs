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
//! activated APS state (`aps-state.plist`), the chat-id registry
//! (`chats.json`), and the per-chat context window the agent's memory rides on
//! (`history.json`). A restart that finds a matching session with a still-fresh
//! PET *skips* the credential prompts and the GSA SRP + 2FA flow entirely (see
//! `signin_attempt`'s resume fast-path); only a first run — or a session whose
//! PET has aged past the grace window — prompts.
//!
//! Signatures verified against the vendored rustpush revision (see
//! `vendor/RUSTPUSH_REV`); rustpush has no stable API, so re-check them when you
//! bump the vendor pin.

use std::collections::{hash_map::Entry, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use log::info;
use omnisette::{AnisetteClient, AnisetteProvider, AnisetteState, DefaultAnisetteProvider};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use rustpush::{
    authenticate_apple, request_update_account, APSConnection, APSState, ArcAnisetteClient,
    Attachment, ChangeParticipantMessage, ConversationData, EditMessage, IDSNGMIdentity,
    IMClient, IndexedMessagePart,
    LoginClientInfo, LoginDelegate, LoginState, MMCSFile, Message, MessageInst, MessagePart,
    MessageParts, MessageType, NormalMessage, OSConfig, PersistAccountData, ReactMessage,
    ReactMessageType, Reaction, RefreshOutcome, UnsendMessage, VerifyBody,
};

use crate::config::SidecarConfig;
use crate::os_config::MacBotConfig;

// ------------------------------------------------------------------ data types

/// Attachments at or below this raw size get their bytes inlined as base64
/// (images and audio only — see `attachment_wants_data`); larger ones are
/// metadata-only so a giant photo can't bloat the webhook payload.
const MAX_ATTACHMENT_DATA_BYTES: usize = 25 * 1024 * 1024;

/// Whether an attachment's bytes are worth inlining into the webhook payload:
/// images and audio are typically small and agent-actionable (a multimodal
/// agent can see / transcribe them); video and other files stay metadata-only.
fn attachment_wants_data(mime: &str) -> bool {
    mime.starts_with("image/") || mime.starts_with("audio/")
}

/// One attachment on an inbound message (image, video, audio, file). Metadata
/// is always present; `data_base64` carries the raw bytes (base64-encoded) for
/// image/audio attachments under `MAX_ATTACHMENT_DATA_BYTES`, so an agent can
/// actually see / process the picture rather than just learning it existed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentInfo {
    /// MIME type as reported by the sender's client (e.g. "image/jpeg").
    pub mime: String,
    /// Apple UTI type identifier (e.g. "public.jpeg").
    pub uti: String,
    /// File name, when the sender's client provided one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Size in bytes.
    pub size: usize,
    /// Base64-encoded raw bytes — only for image/audio attachments small
    /// enough to inline; None otherwise (metadata-only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
}

/// A tapback reaction as an inbound event: someone reacted to a message
/// instead of writing one. Delivered to the agent like any other message, so
/// it can choose to react / reply / stay silent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReactionInfo {
    /// Canonical reaction name: one of love / like / dislike / laugh /
    /// emphasize / question (the agent's own reaction vocabulary), or the raw
    /// emoji for emoji tapbacks.
    pub reaction: String,
    /// False when the sender *removed* an existing reaction (un-tapback).
    pub added: bool,
    /// guid of the message that was reacted to.
    pub target_guid: String,
    /// Text of the reacted-to message, as reported by Apple (absent for
    /// attachment-only targets).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_text: Option<String>,
}

/// An @mention in an outgoing message: the literal substring to highlight
/// (e.g. "@John") plus the mentioned person's handle. On the wire each becomes
/// a `MessagePart::Mention` (`<mention uri="…">text</mention>`), which Apple
/// clients render as a tappable mention.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mention {
    /// The literal text appearing in the message that gets highlighted (e.g.
    /// "@John"). It must occur verbatim in the message text.
    pub text: String,
    /// The mentioned person's handle — a participant's address, with or
    /// without a `mailto:`/`tel:` scheme (e.g. "john@example.com").
    pub address: String,
}

/// A message *event* as an inbound event: someone edited or unsent a message
/// instead of writing a new one, or the group's membership changed. The change
/// itself engages the gate (whoever changed things wakes the bot); `reply_guid`
/// carries the edited/unsent message's guid, so the agent can reply to / edit /
/// unsend exactly that message. For edits, the message's new content rides in
/// the inbound `text`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageEventInfo {
    /// "edit", "unsend", or "members" (a group membership change).
    pub kind: String,
    /// guid of the message that was edited or unsent (for "members", the
    /// change push's own guid — there is no message to target).
    pub target_guid: String,
}

/// One recent message in a chat's history — the conversation context the pump
/// attaches to each inbound message when `history.context` is on (see
/// `agent.rs` for how it reaches the webhook payload / prompt).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryMessage {
    /// The sender's handle (email or phone); None for synthetic events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The message's guid — what an agent references as a react/reply
    /// `target_guid`.
    pub guid: String,
    /// Original send time, ms since the Unix epoch; None = unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<u64>,
    /// True when the bot itself sent this message (an echo of its own send).
    #[serde(default)]
    pub is_from_me: bool,
    /// Attachments on this message — metadata only (base64 data stripped) so a
    /// day of pictures can't bloat the context window; the triggering message
    /// carries the full data.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentInfo>,
    /// Set when the history entry is a tapback reaction rather than a message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reaction: Option<ReactionInfo>,
    /// Set when the history entry is a message event (an edit or unsend)
    /// rather than a plain message; `guid` is then the edited/unsent
    /// message's guid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<MessageEventInfo>,
}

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
    /// The guid of the message this one is an inline reply to, if any —
    /// drives the engagement gate's reply-to-bot detection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_guid: Option<String>,
    /// The message's original send time, ms since the Unix epoch (the IDS
    /// envelope's `"e"` field). Lets the engagement gate tell a genuinely
    /// new message from the conversation backlog Apple re-delivers when a
    /// device registers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<u64>,
    /// Attachments on this message (images, video, audio, files) — empty for
    /// plain-text messages. Image/audio attachments carry their bytes as
    /// `data_base64` (see [`AttachmentInfo`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentInfo>,
    /// Set when this inbound is a tapback reaction (someone reacting to a
    /// message) rather than a text message; `reply_guid` then carries the
    /// reacted-to message's guid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reaction: Option<ReactionInfo>,
    /// Set when this inbound is a message event (someone editing or unsending
    /// a message) rather than a new message; `reply_guid` then carries the
    /// edited/unsent message's guid. For edits, `text` carries the message's
    /// new content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<MessageEventInfo>,
    /// Whether the sender is one of the bot's owner addresses (set by the
    /// forwarder before webhook delivery, so the agent can weigh whose
    /// instructions to trust).
    #[serde(default)]
    pub is_owner: bool,
    /// The bot's owner addresses (account addresses + configured owners),
    /// set by the forwarder for the agent's system prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owner_addresses: Vec<String>,
    /// The chat's recent messages (oldest first), attached by the pump when
    /// `history.context` is on — the agent's conversation context. Empty when
    /// the context feature is off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<HistoryMessage>,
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
    /// The bot's own handles, learned at sign-in (see
    /// [`ChatRegistry::set_self_handles`]). A DM's identity is the *other*
    /// party, so these are excluded from the DM key (see [`conversation_key`]);
    /// a group's key is its wire GUID, so they don't affect it. Not persisted —
    /// re-set each run. Empty until sign-in, when DMs fall back to keying on
    /// the whole roster.
    #[serde(skip)]
    self_handles: Vec<String>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatEntry {
    pub chat_id: i64,
    pub participants: Vec<String>,
    pub chat_name: Option<String>,
    /// Participant-change counter for this chat (bumped each time the bridge
    /// adds/removes someone); goes out as the change message's group version.
    /// Old registries without the field load as 0.
    #[serde(default)]
    pub group_version: u64,
    /// The conversation's wire identity: Apple's group GUID (`gid` on the
    /// wire), recorded once a push carries one. A group carrying it is keyed by
    /// `gid:<guid>` (see [`conversation_key`]), so its id never moves as
    /// membership changes, and every send reuses it instead of minting a fresh
    /// one. A chat Apple hasn't assigned a GUID to stays `None` — roster-keyed,
    /// with sends minting a per-message identity until one is seen. Old
    /// registries without the field load as `None`.
    #[serde(default)]
    pub thread_guid: Option<String>,
}

impl ChatRegistry {
    /// In-memory-only registry (ids start at 1 and are not persisted).
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            next_id: 1,
            self_handles: Vec::new(),
            path: None,
        }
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
                    reg.migrate_keys();
                }
                Err(e) => log::warn!("chat registry unreadable ({e}); starting fresh"),
            }
        }
        reg
    }

    /// Record the bot's own handles (learned at sign-in). A DM's identity is the
    /// *other* party, so these handles are excluded from the DM key (see
    /// [`conversation_key`]); a group's key is its wire GUID, so they don't touch
    /// it. Re-keys existing entries so any DMs already keyed on the whole roster
    /// adopt the other-party key — ids never move. No-op on an empty list (the
    /// not-yet-signed-in fallback keys DMs on the roster).
    pub fn set_self_handles(&mut self, handles: Vec<String>) {
        if handles.is_empty() {
            return;
        }
        self.self_handles = handles;
        self.migrate_keys();
    }

    /// Re-key every persisted entry to its canonical [`chat_key`], preserving
    /// each chat's id, so a registry written by an older key scheme upgrades
    /// cleanly (ids — what agents key per-chat state on — never move). Two
    /// entries that canonicalize to the same key are the same conversation; the
    /// lower id wins and the other is dropped.
    fn migrate_keys(&mut self) {
        let old_keys: Vec<String> = self.entries.keys().cloned().collect();
        let mut migrated = 0;
        for old_key in old_keys {
            let Some(entry) = self.entries.remove(&old_key) else {
                continue;
            };
            let new_key =
                conversation_key(&entry.participants, entry.thread_guid.as_deref(), &self.self_handles);
            if new_key != old_key {
                migrated += 1;
            }
            let collide = self.entries.contains_key(&new_key);
            if collide && entry.chat_id > self.entries[&new_key].chat_id {
                continue; // the existing entry keeps the lower id; this is the duplicate
            }
            self.entries.insert(new_key, entry);
        }
        if migrated > 0 {
            log::info!("re-keyed {migrated} chat(s) to canonical membership keys");
            self.save();
        }
    }

    /// Assign (or reuse) an integer chat id for a conversation. `key` is a stable
    /// identifier (see [`chat_key`]). An existing entry has its display
    /// metadata refreshed (renames, participant changes) without the id moving;
    /// a key miss mints a new id. Inbound pushes normally enter through
    /// [`ChatRegistry::resolve_inbound`], which keys a group on its wire GUID
    /// and a DM on the other party; [`ChatRegistry::apply_member_change`]
    /// handles Apple's c=190 push directly.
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
        // Key miss: a genuinely new conversation. The entry starts without a
        // wire GUID, so it is keyed by its (deterministic) canonical roster.
        // The first push carrying Apple's group GUID back-fills `thread_guid`
        // (via `identify_with_version`) and re-keys the chat to `gid:`, after
        // which every send reuses that GUID instead of minting a fresh one per
        // reply.
        let chat_id = self.next_id;
        self.next_id += 1;
        self.entries.insert(
            key,
            ChatEntry {
                chat_id,
                participants,
                chat_name,
                group_version: 0,
                thread_guid: None,
            },
        );
        self.save();
        chat_id
    }

    pub fn lookup(&self, chat_id: i64) -> Option<&ChatEntry> {
        self.entries.values().find(|e| e.chat_id == chat_id)
    }

    /// Bump a chat's participant-change counter and return the new version
    /// (each member change the bridge performs goes out under the next one).
    pub fn bump_group_version(&mut self, chat_id: i64) -> u64 {
        if let Some(e) = self.entries.values_mut().find(|e| e.chat_id == chat_id) {
            e.group_version += 1;
            let v = e.group_version;
            self.save();
            return v;
        }
        1
    }

    /// Replace a chat's participant list (after a member change succeeded), so
    /// subsequent changes compute from the current membership. This is the
    /// cider-initiated mirror of a c=190 push: the same chat keeps its id while
    /// its roster is updated, and the entry is re-keyed to its stable identity
    /// key (`gid:` for a GUID-bearing group, the other party for a DM, the
    /// canonical roster otherwise) so the next inbound message still hits the
    /// existing entry instead of minting a duplicate.
    pub fn set_participants(&mut self, chat_id: i64, participants: Vec<String>) {
        let old_key = self
            .entries
            .iter()
            .find(|(_, e)| e.chat_id == chat_id)
            .map(|(k, _)| k.clone());
        if let Some(old_key) = old_key {
            let mut entry = self.entries.remove(&old_key).expect("key just found");
            entry.participants = participants;
            // A GUID-bearing group keeps its `gid:` key (its identity is stable);
            // a roster-keyed chat re-keys to its new canonical member set; a DM
            // re-keys onto the other party.
            let new_key =
                conversation_key(&entry.participants, entry.thread_guid.as_deref(), &self.self_handles);
            self.entries.insert(new_key, entry);
            self.save();
        }
    }

    /// Apply a membership change reported by Apple (a c=190 push). Returns the
    /// chat's id.
    ///
    /// A group carrying Apple's stable GUID is keyed by that GUID, so the entry
    /// never re-keys — the roster, name, and counter are metadata updated in
    /// place beneath the conversation's fixed identity (exactly how the iPhone
    /// keeps one Messages row stable as members join and leave). A change that
    /// arrives while offline (no entry yet) mints one under the GUID.
    ///
    /// Without a GUID (a transitional group or a DM), the chat is found by its
    /// pre-change roster, then re-keyed to its stable identity key while keeping
    /// the id. If that key is already held by another chat, the two have
    /// converged on the same members: the established entry keeps its id and
    /// adopts the fresher roster, counter, and pushed name.
    pub fn apply_member_change(
        &mut self,
        thread_guid: Option<String>,
        pre_change: &[String],
        new_participants: &[String],
        chat_name: Option<String>,
        group_version: u64,
    ) -> i64 {
        // A group with Apple's stable GUID: the GUID *is* the identity, so the
        // entry lives under `gid:<guid>` and membership is metadata updated in
        // place — the key never moves as the roster changes.
        if let Some(guid) = thread_guid.filter(|_| !new_participants.is_empty()) {
            let gid_key = format!("gid:{guid}");
            if let Some(mut e) = self.entries.remove(&gid_key) {
                e.participants = new_participants.to_vec();
                if let Some(name) = chat_name.as_ref() {
                    e.chat_name = Some(name.clone());
                }
                if group_version > e.group_version {
                    e.group_version = group_version;
                }
                let chat_id = e.chat_id;
                // The `gid:` key never moves — re-insert under the same key.
                self.entries.insert(gid_key, e);
                self.save();
                return chat_id;
            }
            // No entry under the GUID (the change happened while the daemon was
            // offline): mint one, keyed by the stable GUID.
            return self.identify_with_version(
                gid_key,
                new_participants.to_vec(),
                chat_name,
                Some(guid),
                group_version,
            );
        }
        // Without a GUID (a transitional group or a DM): find the chat by its
        // pre-change roster, then re-key it to its stable identity key while
        // keeping the id. If it isn't in the registry, identify mints one.
        let find_key = conversation_key(pre_change, None, &self.self_handles);
        let moving_id = match self.entries.get(&find_key) {
            Some(e) => e.chat_id,
            None => self.identify(find_key.clone(), pre_change.to_vec(), chat_name.clone()),
        };
        if let Some(mut e) = self.entries.remove(&find_key) {
            // Refresh the moving entry with the new roster + pushed metadata.
            e.participants = new_participants.to_vec();
            if chat_name.is_some() {
                e.chat_name = chat_name;
            }
            if group_version > e.group_version {
                e.group_version = group_version;
            }
            // Re-key to the conversation's stable identity key, keeping the id.
            let new_key =
                conversation_key(&e.participants, e.thread_guid.as_deref(), &self.self_handles);
            let surviving_id = match self.entries.entry(new_key) {
                // No collision: clean re-key — the moving chat keeps its id.
                Entry::Vacant(v) => {
                    let id = e.chat_id;
                    v.insert(e);
                    id
                }
                // The key is already held: the two chats have converged on the
                // same members. The established entry keeps its id and adopts
                // the fresher roster, counter, and pushed name; the moving id
                // is retired (never reused).
                Entry::Occupied(mut o) => {
                    let keep = o.get_mut();
                    let established_id = keep.chat_id;
                    let surviving_id = established_id.min(moving_id);
                    keep.chat_id = surviving_id;
                    keep.participants = std::mem::take(&mut e.participants);
                    if e.group_version > keep.group_version {
                        keep.group_version = e.group_version;
                    }
                    if e.chat_name.is_some() {
                        keep.chat_name = e.chat_name.take();
                    }
                    log::info!(
                        "converged chats {established_id} and {moving_id} share one member set; \
                         kept id {surviving_id}"
                    );
                    surviving_id
                }
            };
            self.save();
            return surviving_id;
        }
        moving_id
    }

    /// Resolve an inbound push to a chat id. The id is assigned once and never
    /// re-derived from the roster: a group carrying Apple's stable GUID is keyed
    /// by that GUID (`gid:`), so its key never moves as membership changes — the
    /// roster, name, and version are metadata beneath the conversation's fixed
    /// identity. A DM is keyed by the other party.
    ///
    /// Decision (strict rules, no scoring):
    /// 1. Exact identity-key hit -> refresh the entry's metadata in place.
    /// 2. Exact roster match: the push's members exactly match an existing
    ///    conversation — same chat, no mint. The entry's identity key wins:
    ///    a roster-keyed entry migrates onto its `gid:` key on the first GUID
    ///    sighting; a guid-less push (e.g. an edit/unsend event carrying no
    ///    conversation object) refreshes a gid-keyed entry in place. Exact
    ///    roster match only; no variant/name guessing.
    /// 3. No match -> a genuinely new conversation: mint an id.
    ///
    /// Roster/name freshness is monotonic: a *stale* versioned push (an older
    /// Apple `pv` than stored) keeps the entry's roster and name — a redelivery
    /// can't roll state back — while a fresh or version-less push (synthetic
    /// events, renames) adopts the push's roster and name. The counter and wire
    /// GUID are recorded monotonically either way.
    pub fn resolve_inbound(
        &mut self,
        participants: Vec<String>,
        chat_name: Option<String>,
        group_version: u64,
        thread_guid: Option<String>,
    ) -> i64 {
        // The conversation's identity key: a group carrying Apple's stable GUID
        // is keyed by that GUID (`gid:`), so its id never moves as membership
        // changes; a group without a GUID falls back to its canonical member set
        // (`group:`); a DM is keyed by the other party (`dm:`).
        let key = conversation_key(&participants, thread_guid.as_deref(), &self.self_handles);
        // 1. Exact identity-key hit: refresh the entry's metadata in place.
        if self.entries.contains_key(&key) {
            return self.identify_with_version(
                key,
                participants,
                chat_name,
                thread_guid,
                group_version,
            );
        }
        // 2. Exact roster match: the push's members exactly match an existing
        //    conversation — same chat, no mint. The entry's identity key wins
        //    over the key this push would compute:
        //    - push has a guid, entry is roster-keyed -> migrate the entry onto
        //      its `gid:` key, keeping the id (the first GUID sighting);
        //    - push has no guid (e.g. an edit/unsend event carrying no
        //      conversation object), entry is gid-keyed -> refresh the entry
        //      in place under its `gid:` key (no re-key, no mint).
        //    Exact roster match only; no variant/name guessing. Ties among
        //    equal rosters: lowest chat id — the established conversation.
        let canonical = canonical_participants(&participants);
        if canonical.len() > 2 {
            let old_key = self
                .entries
                .iter()
                .filter(|(_, e)| canonical_participants(&e.participants) == canonical)
                .min_by_key(|(_, e)| e.chat_id)
                .map(|(k, _)| k.clone());
            if let Some(old_key) = old_key {
                let mut entry = self.entries.remove(&old_key).expect("key just matched");
                let chat_id = entry.chat_id;
                // The entry's identity key wins: a first GUID sighting
                // (roster-keyed entry + guid-bearing push) migrates the entry
                // onto its `gid:` key; a guid-less push (or an entry that
                // already carries a guid) keeps the entry where it is — no
                // re-key, no mint.
                let migrate = thread_guid.is_some() && entry.thread_guid.is_none();
                if migrate {
                    entry.thread_guid = thread_guid;
                }
                // Refresh the metadata under the monotonic-freshness rule
                // (same rule as `identify_with_version`: a version-less push
                // is always fresh enough; a stale `pv` keeps the stored
                // roster).
                if chat_name.is_some() {
                    entry.chat_name = chat_name;
                }
                if group_version == 0 || group_version >= entry.group_version {
                    entry.participants = participants;
                    if group_version > entry.group_version {
                        entry.group_version = group_version;
                    }
                }
                let new_key = if migrate { key } else { old_key };
                self.entries.insert(new_key, entry);
                self.save();
                return chat_id;
            }
        }
        // 3. No match: a genuinely new conversation — mint an id.
        self.identify_with_version(key, participants, chat_name, thread_guid, group_version)
    }

    /// Like [`ChatRegistry::identify`], but also records the conversation's
    /// wire identity (Apple's group GUID when the push carried one) and adopts
    /// Apple's membership counter (`pv`) monotonically, so exact-key hits keep
    /// both current (a version of 0 never moves a stored counter backwards).
    ///
    /// Roster/name freshness follows the same monotonic rule: a *stale*
    /// versioned push (an older `pv` than the stored one) keeps the entry's
    /// existing roster and name — a redelivery can't roll state backwards —
    /// while a fresh or version-less push adopts the push's roster and name.
    fn identify_with_version(
        &mut self,
        key: String,
        participants: Vec<String>,
        chat_name: Option<String>,
        thread_guid: Option<String>,
        group_version: u64,
    ) -> i64 {
        // Stale versioned push: keep the stored roster/name (no rollback).
        let (participants, chat_name) = match self.entries.get(&key) {
            Some(e) if group_version > 0 && group_version < e.group_version => {
                (e.participants.clone(), e.chat_name.clone())
            }
            _ => (participants, chat_name),
        };
        let chat_id = self.identify(key, participants, chat_name);
        let mut changed = false;
        if let Some(e) = self.entries.values_mut().find(|e| e.chat_id == chat_id) {
            // Record the wire identity: Apple's group GUID when the push
            // carried one (the stable `gid:` key); a push without one leaves
            // the entry roster-keyed (`thread_guid` stays `None`).
            if let Some(guid) = thread_guid {
                e.thread_guid = Some(guid);
                changed = true;
            }
            // Adopt Apple's membership counter monotonically.
            if group_version > e.group_version {
                e.group_version = group_version;
                changed = true;
            }
        }
        if changed {
            self.save();
        }
        chat_id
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

/// Reduce a raw participant list to its canonical form: normalize every handle
/// to one deterministic URI (phone -> `tel:+<digits>`, email ->
/// `mailto:<lowercased>`), de-dupe, and sort. The registry key is derived from
/// this, so it depends only on *who* is in the conversation — never on how
/// Apple happened to spell or order that particular push's roster.
fn canonical_participants(raw: &[String]) -> Vec<String> {
    let mut p: Vec<String> = raw
        .iter()
        .map(|h| canonical_handle(h))
        .filter(|h| !h.is_empty())
        .collect();
    p.sort();
    p.dedup();
    p
}

/// One handle -> its canonical URI. Emails (with or without a `mailto:`
/// scheme) become `mailto:<lowercased>`; phone numbers (with or without a
/// `tel:` scheme) become `tel:+<digits>` (formatting stripped), so
/// `tel:16144011706`, `+1 (614) 401-1706`, and `tel:+16144011706`
/// canonicalize identically. Anything else is kept trimmed and lowercased.
fn canonical_handle(h: &str) -> String {
    let trimmed = h.trim();
    let lower = trimmed.to_lowercase();
    if lower.contains('@') {
        let body = lower.strip_prefix("mailto:").unwrap_or(lower.as_str());
        format!("mailto:{body}")
    } else if lower.starts_with("tel:")
        || lower.starts_with(|c: char| c.is_ascii_digit() || c == '+')
    {
        let digits: String = lower.chars().filter(|c| c.is_ascii_digit()).collect();
        format!("tel:+{digits}")
    } else {
        lower
    }
}

/// The registry key for a conversation — its stable identity.
///
/// A group carrying Apple's group GUID is keyed by that GUID (`gid:<guid>`):
/// the GUID *is* the conversation's identity (the very thing the iPhone keys
/// its Messages database row by), so the key never moves as membership
/// changes — the roster is metadata beneath it. A group without a GUID falls
/// back to its canonical member set (`group:<roster>`). A DM is keyed by the
/// *other* party alone (`dm:<other>`): the bot's own handles (`self_handles`)
/// are excluded, since the identity of a 1:1 is the person on the other end —
/// not the pair. (Apple reuses one `gid` across unrelated 1:1 chats, so the
/// GUID isn't a DM identity.)
fn conversation_key(
    participants: &[String],
    thread_guid: Option<&str>,
    self_handles: &[String],
) -> String {
    let p = canonical_participants(participants);
    if p.len() > 2 {
        // Group: Apple's stable GUID once known, else the canonical roster.
        match thread_guid {
            Some(g) => format!("gid:{g}"),
            None => format!("group:{}", p.join(",")),
        }
    } else {
        // DM (two or fewer parties): keyed by the other party alone.
        format!("dm:{}", dm_other_party(&p, self_handles))
    }
}

/// The identity of a DM: the roster minus the bot's own handles. Normally that
/// leaves the single other party; if the bot's handles aren't known yet (or the
/// roster is degenerate) it falls back to the whole canonical roster.
fn dm_other_party(canonical: &[String], self_handles: &[String]) -> String {
    let others: Vec<&str> = canonical
        .iter()
        .map(|s| s.as_str())
        .filter(|h| !self_handles.iter().any(|me| handle_key(h) == handle_key(me)))
        .collect();
    if others.is_empty() {
        canonical.join(",") // only the bot (degenerate) — key on the roster
    } else {
        others.join(",") // the other party (normally exactly one)
    }
}

/// Test convenience: the roster-only key ([`conversation_key`] with no wire
/// GUID and no known self handles, so DMs key on the whole roster). Production
/// code calls [`conversation_key`] directly — it knows the bot's handles, so a
/// DM keys on the other party.
#[cfg(test)]
fn chat_key(participants: &[String]) -> String {
    conversation_key(participants, None, &[])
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

/// Read a 2FA code from the controlling terminal, re-prompting until the user
/// enters exactly 6 digits. Stray terminal bytes (control characters, escape
/// sequences, padding whitespace) are stripped — only the digits matter — so
/// the code that reaches Apple's request header is always a clean 6-digit
/// value (the vendored verify path does `HeaderValue::from_str(&code)
/// .unwrap()`, which panics on anything else).
fn read_tty_2fa_code(prompt: &str) -> Result<String> {
    use std::io::{BufRead, Write};
    let mut tty = std::fs::File::options().read(true).write(true).open("/dev/tty")?;
    let mut reader = std::io::BufReader::new(tty.try_clone()?);
    loop {
        write!(tty, "{prompt}")?;
        tty.flush()?;
        let mut line = String::new();
        reader.read_line(&mut line)?;
        match sanitize_2fa_code(&line) {
            Some(code) => return Ok(code),
            None => {
                writeln!(tty, "  please enter the 6-digit code from your device (digits only).")?;
            }
        }
    }
}

/// Keep only the ASCII digits of `line`; `Some` when exactly 6 remain.
/// Anything else (too short, too long, no digits) is `None` -> re-prompt.
/// ANSI/CSI escape sequences are stripped first — their parameter digits
/// (e.g. the "25" in `ESC [ ? 25h`) are not part of the code.
fn sanitize_2fa_code(line: &str) -> Option<String> {
    let mut digits = String::new();
    let mut in_escape = false;
    let mut in_csi = false; // ESC [ ... : stays escaped until a final byte
    for c in line.chars() {
        if in_escape {
            if !in_csi && c == '[' {
                in_csi = true;
            } else if ('@'..='~').contains(&c) {
                // Final byte: sequence done (covers ESC M-style two-chars too).
                in_escape = false;
                in_csi = false;
            }
            continue;
        }
        match c {
            '\u{1b}' => in_escape = true,
            _ if c.is_ascii_digit() => digits.push(c),
            _ => {} // other control chars / separators: ignored
        }
    }
    (digits.len() == 6).then_some(digits)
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
/// e.g. `mailto:A.B@x.com` and `a.b@x.com` both key to `abxcom`. Also used by
/// `security::AccessPolicy` for owner/allowlist comparison.
pub fn handle_key(h: &str) -> String {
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

/// Whether Apple refused the *anisette machine identity* itself (as opposed to
/// a transient network/provisioning hiccup). Since late Dec 2026 Apple
/// deterministically refuses roughly half of freshly provisioned identities
/// with these provenance codes — `-29004` "environment mismatch" plus the
/// sibling `-80044` / `-80045`. Retrying the *same* machine never gets
/// through, so the remedy is a fresh ADI against the same stable device
/// identity: the sign-in loop reprovisions ([`fresh_anisette_client`]) before
/// retrying on these.
fn is_identity_refusal(msg: &str) -> bool {
    msg.contains("-29004")
        || msg.contains("-80044")
        || msg.contains("-80045")
        || msg.contains("environment mismatch")
}

/// Whether a sign-in failure is worth retrying. Two broad classes qualify:
///   * machine-identity refusals ([`is_identity_refusal`]) — recovered by
///     reprovisioning a fresh ADI machine (same stable device identity),
///     which the caller does before retrying;
///   * transient failures — recovered by retrying with the *same* persisted
///     in-process identity (which also means a fresh connection, no
///     re-provisioning):
///     - transient network errors (timeouts, resets) — a fresh connection can
///       recover a stalled request;
///     - transient anisette/provisioning errors (e.g. a `502` from Apple's
///       provisioning endpoint) — a retry recovers these;
///     - 2FA-delivery rejections and transient server error pages — see below.
/// Credentials / 2FA errors are *not* retryable this way and fall through, so
/// the caller gives up (or surfaces them) instead of burning attempts. The GSA
/// error's Display is `"{message} ({ec})"`, so a substring match on the
/// formatted error is enough.
fn is_retryable_signin(msg: &str) -> bool {
    // Machine-identity refusals: the caller reprovisions a fresh machine.
    let identity_refusal = is_identity_refusal(msg);
    // Transient network errors: a retry = a fresh connection, which can
    // recover a stalled request.
    let transient_network = msg.contains("timed out")
        || msg.contains("timeout")
        || msg.contains("Connection reset")
        || msg.contains("connection closed");
    // Transient anisette/provisioning errors (e.g. 502 from Apple): a retry
    // recovers these.
    let transient_anisette =
        msg.contains("Failed getting anisette data") || msg.contains("Provisioning socket error");
    // 2FA-delivery (send_2fa) rejections after its own retries: a 401/403 here
    // is a session-level rejection, so the retry mints a fresh GSA session
    // rather than re-hammering the same refused one.
    let transient_2fa = msg.contains("2fa delivery failed");
    // Transient server error pages: an Apple endpoint answered with HTML (or
    // other non-plist) where a plist was expected — typically a 5xx/throttle
    // error page rather than a malformed-request problem. Re-issuing the
    // request recovers these, and this happens before the 2FA prompt, so
    // retrying consumes no code.
    let transient_parse = msg.contains("Failed to parse a plist");
    identity_refusal || transient_network || transient_anisette || transient_2fa || transient_parse
}

/// Build an in-process anisette client bound to the stable hardware device
/// identity. On a restart it *reuses* the persisted machine record when one
/// exists, so the device keeps telling Apple one coherent story and — crucially
/// for silent resume — the persisted session material stays bound to the same
/// anisette machine: the lightweight `apptokens` mint then succeeds with no 2FA
/// prompt, instead of re-rolling Apple's ~50%-per-machine `-29004` refusal
/// lottery on every restart. When no record exists yet (first run, or a
/// re-provision that wiped it) it binds a fresh machine to the hardware UUID —
/// the machine record (mid / client secret / metadata / rinfo) is provisioned
/// against Apple's GSA, but the keychain identifier (and hence `X-Mme-Device-Id`
/// / `X-Apple-I-MD-LU`) stays the same, so the machine still tells Apple one
/// coherent device story (exactly how a real Mac behaves when its disk is
/// erased: same IOPlatformUUID, fresh anisette identity). Callers that intend a
/// genuine re-provision drop the stale persisted record before/alongside this so
/// the next `get_anisette_headers` call mints a fresh one.
fn fresh_anisette_client(
    login_info: &LoginClientInfo,
    anisette_dir: &Path,
    device_uuid: &str,
) -> ArcAnisetteClient<DefaultAnisetteProvider> {
    // Reuse the persisted machine when one exists (stable identity across
    // restarts → the session material stays bound to it → silent mint);
    // otherwise bind a fresh machine to the hardware UUID.
    let config_path = anisette_dir.join("state.plist");
    let state: AnisetteState = plist::from_file(&config_path)
        .unwrap_or_else(|_| AnisetteState::with_device_uuid(device_uuid));
    Arc::new(tokio::sync::Mutex::new(AnisetteClient::new(DefaultAnisetteProvider {
        login_info: login_info.clone(),
        configuration_path: anisette_dir.to_path_buf(),
        state: Some(state),
    })))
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
/// never sees a stale PET even within this window; if that silent re-login
/// lands on a 2FA challenge, the challenge is driven to completion through the
/// same state machine as a full sign-in (fresh tokens are already persisted).
/// The ~30-min bound only decides how long a session can sit idle before a
/// full re-sign-in is preferable to resuming it.
const RESUME_PET_GRACE: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// The resume gate: a persisted session is reusable *without* re-entering
/// credentials when it belongs to the account being signed in (matching
/// username, non-empty ADSID, non-zero DSID) **and** it carries material to
/// mint a fresh PET without a prompt — a fresh PET, or credentials (the
/// stored hashed password or a valid long-lived HB token) the silent refresh
/// can re-login with. The credential check lives on the account
/// ([`rustpush::AppleAccount::has_resumable_session`]); this pure predicate is
/// the rest of the decision, factored out so it is trivially unit-testable.
/// When it returns false the caller falls back to a full GSA SRP + 2FA
/// sign-in. A session that passes the gate still gets its PET refreshed (via
/// [`rustpush::AppleAccount::refresh_pet`]) before the delegate step, so the
/// idmsa edge never sees a stale PET.
fn persisted_session_resumable(
    persisted_username: &str,
    apple_id: &str,
    adsid: &str,
    dsid: u64,
    session_resumable: bool,
) -> bool {
    persisted_username == apple_id && !adsid.is_empty() && dsid != 0 && session_resumable
}

/// Decision 2 of the resume flow: has the machine changed since the session
/// was issued? The session records the anisette machine (`mid`) it was bound
/// to as `machine_id`; compare it with the machine the anisette client
/// presents *now*. A re-provision (identity refusal) presents a fresh `mid`,
/// so the recorded binding no longer matches and the session must be re-bound
/// with a silent re-login. A session with no recorded binding (an
/// `account.plist` persisted before machine-binding was recorded) — or a
/// machine that can't be read — is treated as *changed*, the safe side of the
/// invariant "the persisted session is only valid for the machine it was
/// issued for": the first resume re-binds and records the binding.
fn machine_unchanged(recorded: Option<&str>, current: Option<&str>) -> bool {
    match (recorded, current) {
        (Some(r), Some(c)) => r == c,
        _ => false,
    }
}

// ------------------------------------------------------------------ sign-in

/// One sign-in attempt: construct an `AppleAccount` with session persistence
/// wired in, then drive the GSA login + 2FA state machine (the same states
/// `AppleAccount::login_with_anisette` handles, with cider's best-effort
/// delivery-trigger semantics).
///
/// The resume flow is three linear decisions, each just the one invariant
/// applied in order — *the persisted session is only valid for the machine it
/// was issued for; change the machine and the session must be re-bound*:
///
///   1. Is there a persisted session to resume?  No → full GSA SRP + 2FA
///      sign-in.  Yes → 2.
///   2. Has the machine changed since it issued?  Yes → re-bind with a silent
///      credential re-login (no password prompt; a 2FA code only if Apple
///      asks).  No → 3.
///   3. Is the PET fresh?  Yes → use it (silent).  No → mint a fresh one from
///      the stored session material (one round trip, no prompt); a mint that
///      fails falls back to the silent re-login.
///
/// Persistence: `persisted` (reloaded from `account.plist` by the caller, if
/// any) seeds the account, and the `update_persist` callback writes the
/// session material (tokens, dsid, adsid, hashed password, machine binding)
/// back to `account_path` as the login flow produces it — so a restart reuses
/// the session instead of discarding it. 2FA codes are read from /dev/tty
/// only.
///
/// `force_full` skips the resume decisions and always runs the full GSA SRP +
/// 2FA flow — used when the persisted session's PET has been rejected (e.g.
/// the delegate step 401s on a stale PET), so a fresh PET is minted rather
/// than reusing one the edge won't accept.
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

    // --- Decision 1: is there a persisted session to resume? ----------------
    // Resumable when it belongs to the account being signed in (matching
    // username, ADSID, DSID) *and* carries material to get a fresh PET without
    // re-entering credentials (a fresh PET, or stored credentials for a silent
    // re-login). `RESUME_PET_GRACE` bounds how idle a session can get before a
    // full re-sign-in is preferable. `force_full` skips resume entirely.
    let session_resumable = account.has_resumable_session(RESUME_PET_GRACE);
    let resumable = !force_full
        && account.persisted.as_ref().map_or(false, |p| {
            persisted_session_resumable(&p.username, apple_id, &p.adsid, p.dsid, session_resumable)
        });

    if resumable {
        // --- Decision 2: has the machine changed since the session issued? --
        // The session records the anisette machine (`machine_id`) it was bound
        // to; compare it with the machine the anisette client presents *now*.
        // A re-provision (identity refusal) presents a fresh `mid`, so the
        // recorded binding no longer matches. When the machine changed (or was
        // never recorded), the session must be re-bound: a silent credential
        // re-login re-establishes it against the current machine — no password
        // prompt, and a 2FA code only if Apple asks.
        let recorded = account
            .persisted
            .as_ref()
            .and_then(|p| p.machine_id.as_deref());
        let current = account
            .get_anisette()
            .await
            .ok()
            .and_then(|d| d.machine_identity().map(str::to_string));
        if !machine_unchanged(recorded, current.as_deref()) {
            log::info!(
                "resuming persisted session for {apple_id}: machine changed \
                 (recorded {recorded:?}, current {current:?}) — re-binding with a \
                 silent re-login"
            );
            let initial = account.login_email_pass(apple_id, &password_hash).await?;
            return drive_login_state(account, initial, apple_id, &password_hash).await;
        }

        // --- Decision 3: is the PET fresh? ----------------------------------
        // Machine unchanged, so the stored session material is still valid
        // here. `refresh_pet` keeps a still-valid PET as-is and mints a fresh
        // one (from the stored session material, one round trip, no prompt)
        // when it has expired, so the idmsa edge never 401s on a stale PET. A
        // silent refresh that lands on a 2FA challenge is driven to completion
        // through the shared state machine; only a transient refresh failure
        // falls through to the full sign-in below.
        match account.refresh_pet().await {
            Ok(RefreshOutcome::Pet(_)) => {
                log::info!(
                    "resuming persisted session for {apple_id} on the same machine \
                     (PET fresh, no 2FA prompt) — skipping GSA + 2FA"
                );
                return Ok(account);
            }
            Ok(RefreshOutcome::Challenge(state)) => {
                log::info!(
                    "resuming persisted session for {apple_id}: silent refresh needs \
                     a 2FA challenge — driving it to completion"
                );
                return drive_login_state(account, state, apple_id, &password_hash).await;
            }
            Err(e) => {
                log::warn!(
                    "PET refresh failed ({e:#}); falling back to full sign-in for {apple_id}"
                );
            }
        }
    }

    // Decision 1 "no" (no resumable session), or Decision 3's refresh failed:
    // run the full GSA SRP + 2FA sign-in. The full flow reuses the stored
    // username + hashed password, so only a 2FA code is re-entered, not the
    // full credentials.
    let initial = account.login_email_pass(apple_id, &password_hash).await?;
    drive_login_state(account, initial, apple_id, &password_hash).await
}

/// Drive a login state machine to completion: resolve 2FA challenges (reading
/// codes from /dev/tty as needed) until the session is `LoggedIn`, or usable
/// via a persisted PET for `NeedsExtraStep`. Shared by the full sign-in path
/// and the resume fast-path — a silent refresh that lands on a challenge is
/// resolved through exactly the same machinery.
async fn drive_login_state<T: AnisetteProvider>(
    mut account: rustpush::AppleAccount<T>,
    initial_state: LoginState,
    apple_id: &str,
    password_hash: &[u8],
) -> Result<rustpush::AppleAccount<T>> {
    let mut response = initial_state;
    loop {
        match response {
            LoginState::Needs2FAVerification => {
                response =
                    account.verify_2fa(read_tty_2fa_code("2FA code: ").unwrap_or_default()).await?;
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
                        read_tty_2fa_code("2FA code (no SMS? force one at iCloud.com): ").unwrap_or_default(),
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
    /// Every address reachable on the signed-in account (pulled at connect
    /// time via `get_possible_handles`) — the auto-discovered owner addresses
    /// for `security::AccessPolicy`.
    account_handles: Mutex<Vec<String>>,
    tx: mpsc::Sender<InboundMessage>,
    /// The connected client, set by `connect()`. Shared (Arc) so the pump and
    /// `send_reply` can both use it.
    client: Mutex<Option<Arc<IMClient>>>,
    /// Per-chat recent-message history, shared between the inbound pump (which
    /// records received messages) and the send methods (which record the bot's
    /// own sends / edits / unsends / reactions), so the agent's context window
    /// always shows what the bot did — even when Apple never echoes a send
    /// back as a push. Persisted under the state dir (`history.json`) so the
    /// window — the bot's memory across restarts — survives them.
    history: Arc<Mutex<HashMap<i64, VecDeque<HistoryMessage>>>>,
}

impl ImessageTransport {
    pub fn new(cfg: SidecarConfig, os_config: MacBotConfig, tx: mpsc::Sender<InboundMessage>) -> Self {
        // Chat ids are part of the webhook contract, so the registry persists
        // under the state dir (restarts keep handing agents the same ids).
        let registry = ChatRegistry::persistent(cfg.device.state_dir.join("chats.json"));
        // The context window persists too: without it every restart would
        // hand the agent a blank-slate conversation (its memory is the window
        // attached to each call, see `history:` config).
        let history = load_history(&cfg.device.state_dir.join("history.json"));
        Self {
            os_config: Arc::new(os_config),
            cfg,
            registry: Arc::new(Mutex::new(registry)),
            my_handles: Mutex::new(Vec::new()),
            account_handles: Mutex::new(Vec::new()),
            tx,
            client: Mutex::new(None),
            history: Arc::new(Mutex::new(history)),
        }
    }

    /// Every address reachable on the signed-in account (auto-pulled owner
    /// addresses). Empty until `connect()` has fetched the handle list.
    pub fn account_addresses(&self) -> Vec<String> {
        self.account_handles.lock().unwrap().clone()
    }

    /// One-time interactive sign-in + device registration. Persists state under
    /// `state_dir` so subsequent runs skip the prompts.
    pub async fn connect(&self) -> Result<()> {
        // Ensure the state dir exists (mode 0700 — it holds account material).
        std::fs::create_dir_all(&self.cfg.device.state_dir)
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
        let account_path = self.cfg.device.state_dir.join("account.plist");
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
        // In-process ClearADI provider: mints and persists the anisette machine
        // identity directly — one deterministic identity bound to our hardware
        // UUID, provisioned against Apple's GSA once, then reused. No third-party
        // anisette server, no per-attempt cache wipe. The login closures feed
        // credentials to the sign-in flow — 2FA, if Apple asks, is read from
        // /dev/tty here (never env/argv).
        //
        // Apple's GSA runs a provenance check at sign-in: the platform we claim
        // in X-MMe-Client-Info must match the platform that minted the anisette
        // machine-id (ADI). ClearADI provisions the ADI under the very same
        // `login_client_info()` it presents, so the two always agree — a
        // mismatched platform is refused with -29004.
        let login_info = self.os_config.login_client_info();
        // Build the anisette provider *once*, outside the retry loop: the
        // in-process identity is deterministic and persisted, so a retry reuses
        // the same machine-id rather than minting a fresh one. Bind the machine
        // identity to the hardware UDID so X-Mme-Device-Id / X-Apple-I-MD-LU
        // match the platform UUID the NAC validation blob embeds — one coherent
        // device story across the anisette, GSA, and NAC layers (a real Mac's
        // anisette device-id *is* its IOPlatformUUID).
        let anisette_dir = self.cfg.device.state_dir.join("anisette");
        let device_uuid = self.os_config.get_device_uuid();
        let mut anisette = fresh_anisette_client(&login_info, &anisette_dir, &device_uuid);
        // Apple has been known to refuse freshly-provisioned machine identities
        // at GSA sign-in (since late Dec 2026 roughly half of new ones come
        // back with `-29004` "environment mismatch", or the sibling provenance
        // refusals `-80044`/`-80045`). Those refusals are deterministic for a
        // given machine — retrying the *same* ADI can never succeed — so on an
        // identity refusal the loop reprovisions a fresh machine (same stable
        // device identity) and rides any correlated degradation window out with
        // a patient progressive backoff.
        const MAX_SIGNIN_ATTEMPTS: u32 = 40;
        let mut account = None;
        for attempt in 1..=MAX_SIGNIN_ATTEMPTS {
            match signin_attempt(
                &apple_id,
                password_hash.clone(),
                login_info.clone(),
                Arc::clone(&anisette),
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
                        // On an identity refusal, mint a fresh ADI machine: the
                        // refused one is deterministically rejected, so retrying
                        // it can never succeed. Drop the stale machine record and
                        // rebuild the provider against the same stable device
                        // identity — the next attempt re-provisions and presents
                        // the new machine-id (no re-prompt: the device story is
                        // unchanged, only the machine record is new).
                        if is_identity_refusal(&msg) {
                            let _ = std::fs::remove_file(anisette_dir.join("state.plist"));
                            anisette =
                                fresh_anisette_client(&login_info, &anisette_dir, &device_uuid);
                            log::info!(
                                "sign-in attempt {attempt}: identity rejected ({msg}); \
                                 re-provisioning a fresh anisette machine"
                            );
                        }
                        // Two backoff classes, both on tight ramps so a run of
                        // refusals doesn't idle for tens of minutes:
                        //  - A 2FA-delivery rejection is usually account-level
                        //    rate limiting (from repeated sign-ins), not a bad
                        //    identity, so space retries out progressively before
                        //    re-triggering delivery and keeping the throttle alive.
                        //  - Other transient failures (identity refusals, HTML
                        //    error pages, provisioning 5xx) cluster in correlated
                        //    degradation windows; each refusal re-provisions a
                        //    fresh machine (cheap), so a short progressive ramp
                        //    rides the window out without hammering or idling.
                        let delay = if msg.contains("2fa delivery failed") {
                            (10 * attempt).min(60) as u64
                        } else {
                            (2 * attempt).min(30) as u64
                        };
                        log::warn!(
                            "sign-in attempt {attempt} failed ({msg}); retrying in {delay}s"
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
                let ids_identity_path = self.cfg.device.state_dir.join("ids-identity.bin");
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
                let aps_path = self.cfg.device.state_dir.join("aps-state.plist");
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
                // Remember every address on the account — these become the
                // auto-discovered owner addresses for the security policy
                // (see security.rs / config.yaml `security.owner_addresses`).
                *self.account_handles.lock().unwrap() = handles.clone();
                let handle_path = self.cfg.device.state_dir.join("cider-handle");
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
                    self.cfg.device.state_dir.join("ids-cache"),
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
                        // to mint a fresh PET. The anisette machine identity is
                        // the same in-process one (deterministic + persisted), so
                        // the re-auth reuses it rather than minting a fresh
                        // machine — only the GSA session/PET is refreshed (a 2FA
                        // code is re-entered only if Apple triggers one). If a
                        // re-auth hits an identity refusal (-29004 etc.), the
                        // loop reprovisions a fresh ADI machine (same stable
                        // device identity) before retrying.
                        const MAX_REAUTH_ATTEMPTS: u32 = 6;
                        log::warn!(
                            "post-login attempt {} failed with an auth rejection ({msg}); \
                             re-authenticating to mint a fresh PET",
                            attempt + 1
                        );
                        for reauth_attempt in 1..=MAX_REAUTH_ATTEMPTS {
                            match signin_attempt(
                                &apple_id,
                                password_hash.clone(),
                                login_info.clone(),
                                Arc::clone(&anisette),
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
                                        // On an identity refusal, mint a fresh ADI
                                        // machine (the refused one is
                                        // deterministically rejected): drop the
                                        // stale record and rebuild the provider
                                        // against the same stable device identity.
                                        if is_identity_refusal(&reauth_msg) {
                                            let _ = std::fs::remove_file(
                                                anisette_dir.join("state.plist"),
                                            );
                                            anisette = fresh_anisette_client(
                                                &login_info,
                                                &anisette_dir,
                                                &device_uuid,
                                            );
                                            log::info!(
                                                "re-authentication attempt {reauth_attempt}: \
                                                 identity rejected ({reauth_msg}); \
                                                 re-provisioning a fresh anisette machine"
                                            );
                                        }
                                        // Progressive backoff: refusals cluster in
                                        // correlated degradation windows, so ride
                                        // the window out instead of hammering.
                                        let delay = (5 * reauth_attempt).min(60) as u64;
                                        log::warn!(
                                            "re-authentication attempt {reauth_attempt} failed \
                                             ({reauth_msg}); retrying in {delay}s"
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

        // Remember the bot's own handle so outbound messages have a `sender`,
        // and so DMs key on the *other* party (the bot's handles are excluded
        // from the DM identity — see `conversation_key`).
        {
            let mut handles = self.my_handles.lock().unwrap();
            if !handles.contains(&my_handle) {
                handles.push(my_handle);
            }
            let snapshot = handles.clone();
            drop(handles);
            self.registry.lock().unwrap().set_self_handles(snapshot);
        }

        // --- 5. Store the client + start the inbound pump ------------------------
        *self.client.lock().unwrap() = Some(Arc::new(im_client));
        self.spawn_pump();
        Ok(())
    }

    /// Send a plain-text iMessage reply to a known chat. Returns the guid of
    /// the sent message (so the engagement gate can track it for
    /// inline-reply detection).
    /// Build the pieces every send needs: a fresh `ConversationData` for the
    /// chat (from the registry) plus the connected client and the bot's sender
    /// handle. All the agent-action send methods share this.
    fn send_context(&self, chat_id: i64) -> Result<(Arc<IMClient>, ConversationData, String)> {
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
            // Reuse the conversation's stored wire identity — Apple's group
            // GUID, once a push has carried one — so every reply rides the
            // same thread; a chat that hasn't seen a GUID yet falls back to a
            // per-message UUID (rustpush's own default).
            sender_guid: Some(
                entry
                    .thread_guid
                    .clone()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            ),
            after_guid: None,
            // The chat's current membership version (rides out as `pv`).
            group_version: entry.group_version,
        };
        Ok((client, conv, sender))
    }

    /// Send a plain text reply to a chat, with optional @mentions: each
    /// mention's `text` is found in `text` (first exact occurrence) and
    /// becomes a highlighted mention part; the rest stays plain text.
    pub async fn send_reply(
        &self,
        chat_id: i64,
        text: String,
        mentions: &[Mention],
    ) -> Result<String> {
        let (client, conv, sender) = self.send_context(chat_id)?;
        // Plain text iMessage: the parts are the text with mentions
        // highlighted (see `build_text_parts`); MessageType::IMessage routes
        // it over iMessage.
        let mut nm = NormalMessage::new(String::new(), MessageType::IMessage);
        nm.parts = build_text_parts(&text, mentions);
        let mut inst = MessageInst::new(conv, &sender, Message::Message(nm));
        client
            .send(&mut inst)
            .await
            .map_err(|e| anyhow::anyhow!("send: {e}"))?;
        // Record the bot's own send in the chat's history so the agent's
        // context sees it (and can target it) even without an echo push.
        self.record_bot_history(
            chat_id,
            HistoryMessage {
                sender: Some(sender),
                text: Some(text),
                guid: inst.id.clone(),
                timestamp: Some(now_ms()),
                is_from_me: true,
                attachments: Vec::new(),
                reaction: None,
                event: None,
            },
        );
        Ok(inst.id.clone())
    }

    /// Edit a message in place: replace its content with new text (and
    /// optional @mentions). The message keeps its guid — it's an update, not
    /// a new send.
    pub async fn edit_message(
        &self,
        chat_id: i64,
        target_guid: &str,
        text: String,
        mentions: &[Mention],
    ) -> Result<()> {
        let (client, conv, sender) = self.send_context(chat_id)?;
        let msg = EditMessage {
            tuuid: target_guid.to_string(),
            // The part index being edited: 0 = the message's text part.
            edit_part: 0,
            new_parts: build_text_parts(&text, mentions),
        };
        let mut inst = MessageInst::new(conv, &sender, Message::Edit(msg));
        client
            .send(&mut inst)
            .await
            .map_err(|e| anyhow::anyhow!("edit: {e}"))?;
        // The edited message keeps its guid: record the change as an event
        // entry keyed on the target, like the pump records inbound events.
        self.record_bot_history(
            chat_id,
            HistoryMessage {
                sender: Some(sender),
                text: Some(text),
                guid: target_guid.to_string(),
                timestamp: Some(now_ms()),
                is_from_me: true,
                attachments: Vec::new(),
                reaction: None,
                event: Some(MessageEventInfo {
                    kind: "edit".to_string(),
                    target_guid: target_guid.to_string(),
                }),
            },
        );
        Ok(())
    }

    /// Unsend (remove) a message from the chat.
    pub async fn unsend_message(&self, chat_id: i64, target_guid: &str) -> Result<()> {
        let (client, conv, sender) = self.send_context(chat_id)?;
        let msg = UnsendMessage {
            tuuid: target_guid.to_string(),
            // The part index being unsent: 0 = the whole (single-part) message.
            edit_part: 0,
        };
        let mut inst = MessageInst::new(conv, &sender, Message::Unsend(msg));
        client
            .send(&mut inst)
            .await
            .map_err(|e| anyhow::anyhow!("unsend: {e}"))?;
        // Record the removal as an event entry keyed on the unsent message's
        // guid, like the pump records inbound events.
        self.record_bot_history(
            chat_id,
            HistoryMessage {
                sender: Some(sender),
                text: None,
                guid: target_guid.to_string(),
                timestamp: Some(now_ms()),
                is_from_me: true,
                attachments: Vec::new(),
                reaction: None,
                event: Some(MessageEventInfo {
                    kind: "unsend".to_string(),
                    target_guid: target_guid.to_string(),
                }),
            },
        );
        Ok(())
    }

    /// Share the bot's generated contact card (vCard) in a chat: a small
    /// `.vcf` file uploaded over MMCS, which Apple clients render as a
    /// tappable contact card the sender can save with one tap. The card is
    /// built from the `vcard:` config section (name + optional photo) and
    /// the bot's own signed-in address — the same handle outbound messages
    /// go out as, so the card always matches how the bot appears in chat.
    pub async fn send_vcard(&self, chat_id: i64) -> Result<String> {
        let (client, conv, sender) = self.send_context(chat_id)?;

        // With the card switched off, fall back to a plain message carrying
        // the bot's address.
        if !self.cfg.vcard.enabled {
            return self
                .send_reply(chat_id, format!("You can reach me at {sender}."), &[])
                .await;
        }

        // Optional photo, read at send time: a missing or unreadable file
        // degrades to a photo-less card rather than failing the send.
        let photo_path: &Path = self.cfg.vcard.photo.as_path();
        let photo = if photo_path.as_os_str().is_empty() {
            None
        } else {
            match std::fs::read(photo_path) {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    log::warn!(
                        "vcard photo {} unreadable ({e}); sending a photo-less card",
                        photo_path.display()
                    );
                    None
                }
            }
        };
        let vcf = crate::vcard::build_vcard(&self.cfg.vcard.name, &sender, photo.as_deref());
        let file_name = crate::vcard::vcard_file_name(&self.cfg.vcard.name);

        // MMCS upload — the same path photos take: chunk + sign the bytes,
        // upload the blob, then reference it from the message.
        let prepared = MMCSFile::prepare_put(vcf.as_bytes())
            .await
            .map_err(|e| anyhow::anyhow!("vcard prepare: {e}"))?;
        let attachment = Attachment::new_mmcs(
            &client.conn.resource,
            &prepared,
            vcf.as_bytes(),
            "text/vcard",
            "public.vcard",
            &file_name,
            |_done, _total| {},
        )
        .await
        .map_err(|e| anyhow::anyhow!("vcard upload: {e}"))?;

        // Attachment-only message: a file with no caption, exactly what an
        // iMessage client produces when you attach without typing anything.
        let msg = NormalMessage {
            parts: MessageParts(vec![IndexedMessagePart {
                part: MessagePart::Attachment(attachment),
                idx: None,
                ext: None,
            }]),
            ..NormalMessage::new(String::new(), MessageType::IMessage)
        };
        let mut inst = MessageInst::new(conv, &sender, Message::Message(msg));
        client
            .send(&mut inst)
            .await
            .map_err(|e| anyhow::anyhow!("send vcard: {e}"))?;
        // Record the card in the chat's history (attachment metadata only —
        // the vcf bytes aren't worth carrying in the context window).
        self.record_bot_history(
            chat_id,
            HistoryMessage {
                sender: Some(sender),
                text: None,
                guid: inst.id.clone(),
                timestamp: Some(now_ms()),
                is_from_me: true,
                attachments: vec![AttachmentInfo {
                    mime: "text/vcard".to_string(),
                    uti: "public.vcard".to_string(),
                    name: Some(file_name),
                    size: vcf.len(),
                    data_base64: None,
                }],
                reaction: None,
                event: None,
            },
        );
        Ok(inst.id.clone())
    }

    /// Send a typing indicator for a chat. `started` = true sends "started
    /// typing" (the animated dots), false sends "stopped typing". Fire-and-
    /// forget: rustpush marks typing as no-response, so no receipt is awaited.
    pub async fn send_typing(&self, chat_id: i64, started: bool) -> Result<()> {
        let (client, conv, sender) = self.send_context(chat_id)?;
        let mut inst = MessageInst::new(conv, &sender, Message::Typing(started, None));
        client
            .send(&mut inst)
            .await
            .map_err(|e| anyhow::anyhow!("typing send: {e}"))?;
        Ok(())
    }

    /// Tapback-react to a message. `reaction` is one of the canonical six
    /// (love/like/dislike/laugh/emphasize/question) or an arbitrary emoji
    /// string. `target_text` is the reacted-to message's text, embedded in the
    /// "Loved …" notification other clients render (rustpush requires it).
    ///
    /// The target is referenced as part 0 (the whole message), which is what
    /// Apple's clients do: rustpush then serializes the reaction's `amk` key
    /// as `p:0/{guid}` — a bare guid there is silently dropped by receivers.
    pub async fn send_reaction(
        &self,
        chat_id: i64,
        target_guid: &str,
        reaction: &str,
        target_text: &str,
    ) -> Result<()> {
        let (client, conv, sender) = self.send_context(chat_id)?;
        let mut inst = MessageInst::new(
            conv,
            &sender,
            Message::React(ReactMessage {
                to_uuid: target_guid.to_string(),
                to_part: Some(0),
                reaction: ReactMessageType::React {
                    reaction: parse_reaction(reaction),
                    enable: true,
                },
                to_text: target_text.to_string(),
                embedded_profile: None,
            }),
        );
        client
            .send(&mut inst)
            .await
            .map_err(|e| anyhow::anyhow!("reaction send: {e}"))?;
        // Record the bot's own tapback in the chat's history, keyed on the
        // reacted-to message, like the pump records inbound reactions.
        self.record_bot_history(
            chat_id,
            HistoryMessage {
                sender: Some(sender),
                text: None,
                guid: target_guid.to_string(),
                timestamp: Some(now_ms()),
                is_from_me: true,
                attachments: Vec::new(),
                reaction: Some(ReactionInfo {
                    reaction: reaction.to_string(),
                    added: true,
                    target_guid: target_guid.to_string(),
                    target_text: if target_text.is_empty() {
                        None
                    } else {
                        Some(target_text.to_string())
                    },
                }),
                event: None,
            },
        );
        Ok(())
    }

    /// Send a quoted / inline reply to `target_guid`. rustpush threads the
    /// quote via `NormalMessage.reply_guid` + `reply_part` (the plist "tg"
    /// field); `reply_part` MUST be set or `send` panics.
    ///
    /// `target_text` is the reacted-to/quoted message's text — its UTF-16
    /// length goes into the quote's length field so Apple's clients render
    /// the quote preview correctly.
    ///
    /// The wire format is Apple's `tg = "r:<part>:<start>:<length>:<UUID>"`
    /// (part 0 = the whole message, start 0, length = the quoted text's
    /// UTF-16 length). rustpush's default `r:<part>:<guid>` is delivered but
    /// *not rendered* as a quote by Apple's clients, so the start/length
    /// fields ride inside `reply_guid` — see [`quoted_reply_fields`].
    pub async fn send_quoted_reply(
        &self,
        chat_id: i64,
        text: String,
        mentions: &[Mention],
        target_guid: &str,
        target_text: &str,
    ) -> Result<String> {
        let (client, conv, sender) = self.send_context(chat_id)?;
        let mut nm = NormalMessage::new(String::new(), MessageType::IMessage);
        nm.parts = build_text_parts(&text, mentions);
        let (part, guid) = quoted_reply_fields(target_text, target_guid);
        nm.reply_part = Some(part);
        nm.reply_guid = Some(guid);
        let mut inst = MessageInst::new(conv, &sender, Message::Message(nm));
        client
            .send(&mut inst)
            .await
            .map_err(|e| anyhow::anyhow!("quoted reply send: {e}"))?;
        // Record the bot's own quoted reply in the chat's history so the
        // agent's context sees it (and can target it) without an echo push.
        self.record_bot_history(
            chat_id,
            HistoryMessage {
                sender: Some(sender),
                text: Some(text),
                guid: inst.id.clone(),
                timestamp: Some(now_ms()),
                is_from_me: true,
                attachments: Vec::new(),
                reaction: None,
                event: None,
            },
        );
        Ok(inst.id.clone())
    }

    /// Add and/or remove people in a chat. Addresses are normalized to the
    /// registry's participant URI form (`mailto:` / `tel:`); removals drop
    /// matching participants and additions append those not yet present (both
    /// matched format-insensitively). The change goes out as a
    /// participant-change message (c=190) carrying the full new list; on
    /// success the registry's participant list is updated so subsequent
    /// changes compute from it.
    pub async fn manage_members(
        &self,
        chat_id: i64,
        add: &[String],
        remove: &[String],
    ) -> Result<()> {
        let (client, conv, sender) = self.send_context(chat_id)?;
        // The change message carries source (current participants, in conv)
        // -> target (the new full list).
        let new_participants = apply_member_changes(&conv.participants, add, remove);
        if new_participants.is_empty() {
            return Err(anyhow::anyhow!("chat would have no participants"));
        }
        if new_participants == conv.participants {
            // Nothing actually changes (e.g. adding an existing member).
            return Ok(());
        }
        // Bump the chat's group version; the change goes out under it.
        let group_version = {
            let mut registry = self.registry.lock().unwrap();
            registry.bump_group_version(chat_id)
        };
        // Keep a copy of the new list for the registry update after the send.
        let registry_list = new_participants.clone();
        let mut inst = MessageInst::new(
            conv,
            &sender,
            Message::ChangeParticipants(ChangeParticipantMessage {
                new_participants,
                group_version,
            }),
        );
        client
            .send(&mut inst)
            .await
            .map_err(|e| anyhow::anyhow!("member change: {e}"))?;
        // Keep the registry's participant list current for subsequent changes.
        let mut registry = self.registry.lock().unwrap();
        registry.set_participants(chat_id, registry_list);
        Ok(())
    }

    /// Spawn the inbound pump: read APNs push, decode via `IMClient::handle`,
    /// convert to `InboundMessage`, forward to the channel, and acknowledge
    /// received messages with delivery/read receipts (config-gated).
    fn spawn_pump(&self) {
        let client = self.client.lock().unwrap().clone().expect("connect() sets client");
        let conn = client.conn.clone();
        let tx = self.tx.clone();
        let registry = self.registry.clone();
        // Snapshot the bot's own handles (recorded in connect() before the pump
        // starts) so to_inbound can flag echoes of the bot's own sends.
        let my_handles = self.my_handles.lock().unwrap().clone();
        // Receipt + basic-filter snapshot for the receipt gate (receipts
        // acknowledge device-level reception, independent of whether the bot
        // engages — engagement is decided downstream in the forwarder).
        let send_delivery = self.cfg.receipts.delivery;
        let send_read = self.cfg.receipts.read;
        let receipts_in_groups = self.cfg.receipts.groups;
        let group_only = self.cfg.filtering.group_only;
        let chat_filter = self.cfg.filtering.chat_filter.clone();
        // History snapshot (config `history:`): the pump keeps a per-chat
        // recent-message history and — when `history.context` is on — attaches
        // the window to each inbound message, so the agent sees what was said
        // before.
        let hist_context = self.cfg.history.context;
        let hist_lookback_s = self.cfg.history.lookback_s;
        let hist_max = self.cfg.history.max_messages;
        let hist_path = self.cfg.device.state_dir.join("history.json");
        // Tools snapshot (config `tools.auto_rejoin`): re-add the bot
        // automatically when a push shows it was removed from a group.
        let auto_rejoin = self.cfg.tools.auto_rejoin;
        // Shared per-chat history: the pump records inbound messages into it,
        // and the send methods record the bot's own actions into it too.
        let history = self.history.clone();
        tokio::spawn(async move {
            // Every push frame goes into IMClient::handle; real messages
            // (Message::Message) and tapback reactions (Message::React) become
            // InboundMessages (see to_inbound).
            let mut push = conn.subscribe().await;
            loop {
                match push.recv().await {
                    Ok(aps_msg) => {
                        if let Ok(Some(inst)) = client.handle(aps_msg).await {
                            if let Some(mut inbound) =
                                to_inbound(&inst, &registry, &my_handles, &conn, &history).await
                            {
                                // Always record the message in the shared
                                // history: edit/unsend events resolve their
                                // chat by finding the target guid in it, and
                                // the agent's context window (when
                                // `history.context` is on) reads the same
                                // entries.
                                {
                                    let mut history = history.lock().unwrap();
                                    let window = push_history(
                                        &mut history,
                                        &inbound,
                                        now_ms(),
                                        hist_lookback_s,
                                        hist_max,
                                    );
                                    // Persist the window (best-effort) so the
                                    // bot's memory survives the next restart.
                                    save_history(&hist_path, &history);
                                    if hist_context {
                                        inbound.history = window;
                                    }
                                }
                                // A membership change that left the bot out
                                // re-adds it immediately (fire-and-forget, like
                                // receipts): the pushed roster is Apple's ground
                                // truth, so the rejoin only puts the bot back.
                                // Gated by `tools.auto_rejoin` (config).
                                if let (Some(ev), Some(participants)) =
                                    (&inbound.event, &inbound.participants)
                                {
                                    if auto_rejoin
                                        && ev.kind == "members"
                                        && rejoin_roster(participants, &my_handles).is_some()
                                    {
                                        spawn_auto_rejoin(
                                            client.clone(),
                                            registry.clone(),
                                            my_handles.clone(),
                                            inbound.chat_id,
                                            participants.clone(),
                                            inbound.chat_name.clone(),
                                        );
                                    }
                                }
                                // Acknowledge the message with delivery/read
                                // receipts so senders see "Delivered"/"Read" —
                                // proof the daemon actually got it. Group
                                // acks are gated by `receipts.groups`; echoes
                                // of the bot's own sends are not acknowledged.
                                if (send_delivery || send_read)
                                    && !inbound.is_from_me
                                    && (receipts_in_groups || !inbound.is_group)
                                    && (!group_only || inbound.is_group)
                                    && (chat_filter.is_empty()
                                        || chat_filter.contains(&inbound.chat_id))
                                {
                                    if let Some(conversation) = inst.conversation.clone() {
                                        spawn_receipts(
                                            client.clone(),
                                            conversation,
                                            my_handles.clone(),
                                            inst.id.clone(),
                                            send_delivery,
                                            send_read,
                                        );
                                    }
                                }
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

    /// Record one of the bot's own actions (a send, edit, unsend, or
    /// reaction) in a chat's shared history, so the agent's context window
    /// shows what the bot did — even when Apple never echoes the send back
    /// as a push. Retention is unbounded, like the pump's inbound recording;
    /// the bounded context window is sliced at attach time.
    fn record_bot_history(&self, chat_id: i64, entry: HistoryMessage) {
        let mut history = self.history.lock().unwrap();
        let entries = history.entry(chat_id).or_default();
        entries.push_back(entry);
        // Persist (best-effort) so the bot's own actions survive the next
        // restart too.
        save_history(&self.cfg.device.state_dir.join("history.json"), &history);
    }
}

/// Send delivery/read receipts (IDS commands 101/102) acknowledging a received
/// message. The receipt's envelope guid references the acked message, so
/// senders see "Delivered"/"Read" on it — proof the daemon received it. Each
/// receipt is sent in its own task so a slow receipt can't stall the pump.
/// Map a reaction string to rustpush's `Reaction` enum. The six canonical
/// tapbacks map directly; anything else becomes an emoji tapback. (Apple's
/// "!!" tapback is `Emphasize`; LOL is `Laugh`.)
fn parse_reaction(s: &str) -> Reaction {
    match s.trim().to_lowercase().as_str() {
        "love" | "heart" => Reaction::Heart,
        "like" => Reaction::Like,
        "dislike" => Reaction::Dislike,
        "laugh" | "lol" => Reaction::Laugh,
        "emphasize" | "emphasise" | "exclaim" => Reaction::Emphasize,
        "question" => Reaction::Question,
        other => Reaction::Emoji(other.to_string()),
    }
}

/// The `NormalMessage` reply fields for a quoted reply, in Apple's wire
/// format. Apple's clients serialize the plist "tg" key as
/// `r:<part>:<start>:<length>:<UUID>` — part 0 quotes the whole message,
/// start 0 begins at the first character, and length is the quoted text's
/// UTF-16 code-unit count (the same indexing scheme tapback ranges use).
/// rustpush builds tg as `format!("r:{}:{}", reply_part, reply_guid)`, so the
/// `start:length:uuid` triple rides inside `reply_guid`; its own default
/// (`r:<part>:<guid>`) is delivered but silently rendered as a plain message.
fn quoted_reply_fields(target_text: &str, target_guid: &str) -> (String, String) {
    let length = target_text.encode_utf16().count();
    ("0".to_string(), format!("0:{}:{}", length, target_guid))
}

/// Build a text message's parts, highlighting @mentions: scanning `text`
/// left-to-right, each mention whose `text` occurs next (exact match, first
/// occurrence wins) becomes a `MessagePart::Mention` carrying the address as
/// its uri; everything between stays plain `MessagePart::Text`. Mentions
/// whose text never appears are silently skipped, so a sloppy `mentions` list
/// degrades to a plain message rather than failing the send.
fn build_text_parts(text: &str, mentions: &[Mention]) -> MessageParts {
    let mut parts = Vec::new();
    let mut buf = String::new();
    let mut rest = text;
    let mut used = vec![false; mentions.len()];
    while !rest.is_empty() {
        // Does any unused mention start right here?
        let matched = mentions
            .iter()
            .enumerate()
            .find(|(idx, m)| !used[*idx] && !m.text.is_empty() && rest.starts_with(&m.text))
            .map(|(idx, _)| idx);
        match matched {
            Some(idx) => {
                used[idx] = true;
                if !buf.is_empty() {
                    parts.push(text_part(std::mem::take(&mut buf)));
                }
                parts.push(IndexedMessagePart {
                    part: MessagePart::Mention(
                        mention_uri(&mentions[idx].address),
                        mentions[idx].text.clone(),
                    ),
                    idx: None,
                    ext: None,
                });
                rest = &rest[mentions[idx].text.len()..];
            }
            None => {
                let ch = rest.chars().next().expect("non-empty rest");
                buf.push(ch);
                rest = &rest[ch.len_utf8()..];
            }
        }
    }
    if !buf.is_empty() {
        parts.push(text_part(buf));
    }
    if parts.is_empty() {
        parts.push(text_part(String::new()));
    }
    MessageParts(parts)
}

/// A plain-text message part (the same shape `NormalMessage::new` produces).
fn text_part(text: String) -> IndexedMessagePart {
    IndexedMessagePart {
        part: MessagePart::Text(text, Default::default()),
        idx: None,
        ext: None,
    }
}

/// The uri for a mention: keep an existing scheme (`mailto:`/`tel:`/`sms:`),
/// else default to `mailto:` for addresses containing '@' and `tel:` for bare
/// numbers — the same handle conventions the rest of the bridge uses.
fn mention_uri(address: &str) -> String {
    let a = address.trim();
    let lower = a.to_lowercase();
    if lower.starts_with("mailto:") || lower.starts_with("tel:") || lower.starts_with("sms:") {
        a.to_string()
    } else if a.contains('@') {
        format!("mailto:{a}")
    } else {
        format!("tel:{a}")
    }
}

/// Compute a chat's new participant list after adding / removing addresses:
/// removals drop matching participants and additions append those not yet
/// present, both matched format-insensitively (the same `handle_key` the echo
/// skip uses). Addresses are normalized to the registry's URI form
/// (`mention_uri`); empty entries are ignored.
fn apply_member_changes(current: &[String], add: &[String], remove: &[String]) -> Vec<String> {
    let mut out = current.to_vec();
    for r in remove {
        let r = r.trim();
        if r.is_empty() {
            continue;
        }
        let key = handle_key(&mention_uri(r));
        out.retain(|p| handle_key(p) != key);
    }
    for a in add {
        let a = a.trim();
        if a.is_empty() {
            continue;
        }
        let uri = mention_uri(a);
        let key = handle_key(&uri);
        if !out.iter().any(|p| handle_key(p) == key) {
            out.push(uri);
        }
    }
    out
}

fn spawn_receipts(
    client: Arc<IMClient>,
    conversation: ConversationData,
    my_handles: Vec<String>,
    msg_guid: String,
    delivery: bool,
    read: bool,
) {
    tokio::spawn(async move {
        let Some(sender) = my_handles.first().cloned() else {
            log::debug!("no sender handle yet; skipping receipts");
            return;
        };
        let mut conv = conversation;
        // Reference the acked message so the receipt is associated with it.
        conv.after_guid = Some(msg_guid.clone());
        if delivery {
            let mut inst = MessageInst::new(conv.clone(), &sender, Message::Delivered);
            inst.id = receipt_envelope_id(&msg_guid);
            if let Err(e) = client.send(&mut inst).await {
                log::debug!("delivery receipt failed: {e}");
            }
        }
        if read {
            let mut inst = MessageInst::new(conv, &sender, Message::Read);
            inst.id = receipt_envelope_id(&msg_guid);
            if let Err(e) = client.send(&mut inst).await {
                log::debug!("read receipt failed: {e}");
            }
        }
    });
}

/// The auto-rejoin decision: if a membership-change roster leaves the bot out,
/// the target is the pushed members plus the bot added back; `None` = the bot
/// is already in, so no rejoin. "In" is matched format-insensitively (the same
/// `handle_key` the rest of the file uses) so URI-scheme drift can't trigger a
/// spurious re-add.
fn rejoin_roster(participants: &[String], my_handles: &[String]) -> Option<Vec<String>> {
    let sender = my_handles.first()?;
    let present = participants.iter().any(|p| handle_key(p) == handle_key(sender));
    if present {
        return None;
    }
    let mut roster = participants.to_vec();
    roster.push(sender.clone());
    Some(roster)
}

/// Re-add the bot to a group it was just removed from — fired by a
/// membership-change push (c=190) whose roster excludes the bot's handle. One
/// `ChangeParticipants` with the pushed roster plus the bot, under a bumped
/// group version (the push's version was already adopted into the registry by
/// `apply_member_change`). The pushed roster is Apple's ground truth, so the
/// rejoin only puts the bot back — it never fights the group's real
/// membership. Fire-and-forget (like receipts): on success the registry
/// reflects the re-added roster, so the next change computes from it.
fn spawn_auto_rejoin(
    client: Arc<IMClient>,
    registry: Arc<Mutex<ChatRegistry>>,
    my_handles: Vec<String>,
    chat_id: i64,
    participants: Vec<String>,
    cv_name: Option<String>,
) {
    tokio::spawn(async move {
        let Some(sender) = my_handles.first().cloned() else {
            log::warn!("no sender handle yet; skipping auto-rejoin for chat {chat_id}");
            return;
        };
        // Target roster: the pushed members plus the bot added back (the pump
        // only calls this when rejoin_roster found the bot absent).
        let mut roster = participants.clone();
        roster.push(sender.clone());
        // The change goes out under a bumped version, on the conversation's
        // stable wire identity (so the rejoin rides the same thread as the
        // original group, not a fresh one).
        let (group_version, thread_guid) = {
            let mut reg = registry.lock().unwrap();
            let v = reg.bump_group_version(chat_id);
            let guid = reg.lookup(chat_id).and_then(|e| e.thread_guid.clone());
            (v, guid)
        };
        // Source conversation: the pushed roster as it stands (bot removed).
        let conv = ConversationData {
            participants,
            cv_name,
            sender_guid: Some(
                thread_guid.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            ),
            after_guid: None,
            group_version, // the bumped version this change goes out under
        };
        let mut inst = MessageInst::new(
            conv,
            &sender,
            Message::ChangeParticipants(ChangeParticipantMessage {
                new_participants: roster.clone(),
                group_version,
            }),
        );
        match client.send(&mut inst).await {
            Ok(_job) => {
                // The registry reflects the re-added roster, so the next
                // membership change (by anyone) computes from it.
                registry.lock().unwrap().set_participants(chat_id, roster);
                log::info!("auto-rejoined chat {chat_id} after removal");
            }
            Err(e) => log::warn!("auto-rejoin failed for chat {chat_id}: {e}"),
        }
    });
}

/// The receipt's IDS envelope guid: reference the acked message when its guid
/// is a UUID (the normal case), else fall back to a fresh one.
fn receipt_envelope_id(msg_guid: &str) -> String {
    uuid::Uuid::parse_str(msg_guid)
        .map(|u| u.to_string().to_uppercase())
        .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string().to_uppercase())
}

/// Load the persisted chat history from disk. A missing file (first run) or
/// an unreadable one starts fresh — history is best-effort context, not
/// contract data like the chat ids.
fn load_history(path: &Path) -> HashMap<i64, VecDeque<HistoryMessage>> {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<HashMap<i64, VecDeque<HistoryMessage>>>(&bytes)
        {
            Ok(h) => {
                info!("loaded persisted chat history from {}", path.display());
                h
            }
            Err(e) => {
                log::warn!("chat history unreadable ({e}); starting fresh");
                HashMap::new()
            }
        },
        Err(_) => HashMap::new(),
    }
}

/// Persist the chat history (best-effort: a failed write only costs
/// cross-restart memory, never the conversation itself). Called after every
/// recorded message, same as the chat registry.
fn save_history(path: &Path, history: &HashMap<i64, VecDeque<HistoryMessage>>) {
    match serde_json::to_vec_pretty(history) {
        Ok(bytes) => {
            if let Err(e) = std::fs::write(path, bytes) {
                log::warn!("could not persist chat history: {e}");
            }
        }
        Err(e) => log::warn!("could not serialize chat history: {e}"),
    }
}

/// Record `m` in the per-chat history. Retention is unbounded — every message
/// is kept — while the context window returned to attach to a call is a
/// bounded slice (see [`context_window`]). A redelivered guid (APNs can repeat
/// a push) is not recorded twice.
fn push_history(
    history: &mut HashMap<i64, VecDeque<HistoryMessage>>,
    m: &InboundMessage,
    now_ms: u64,
    lookback_s: u64,
    max: usize,
) -> Vec<HistoryMessage> {
    let entries = history.entry(m.chat_id).or_default();
    // An edit/unsend event is *about* an existing message, so its history
    // entry carries the target's guid (what the agent should target later),
    // not the event envelope's own — and it's always recorded (dedup would
    // hide the edit behind the original message it updates).
    let (guid, dedupe) = match &m.event {
        Some(ev) => (ev.target_guid.clone(), false),
        None => match &m.guid {
            Some(g) => (g.clone(), true),
            None => {
                // No guid and no event: nothing to key a history entry on.
                return context_window(entries, now_ms, lookback_s, max);
            }
        },
    };
    if !dedupe || !entries.iter().any(|e| e.guid.eq_ignore_ascii_case(&guid)) {
        entries.push_back(HistoryMessage {
            sender: m.sender.clone(),
            text: m.text.clone(),
            guid,
            timestamp: m.timestamp,
            is_from_me: m.is_from_me,
            // Context entries keep attachment *metadata* (base64 data
            // stripped) so a day of pictures can't bloat the window; the
            // triggering message carries the full data.
            attachments: m
                .attachments
                .iter()
                .map(|a| AttachmentInfo {
                    data_base64: None,
                    ..a.clone()
                })
                .collect(),
            reaction: m.reaction.clone(),
            event: m.event.clone(),
        });
    }
    context_window(entries, now_ms, lookback_s, max)
}

/// The context window to attach to a call: entries within `lookback_s` of
/// `now_ms`, newest `max` kept, oldest first. Read-only — retention keeps
/// everything, this is just the bounded slice the agent sees.
fn context_window(
    entries: &VecDeque<HistoryMessage>,
    now_ms: u64,
    lookback_s: u64,
    max: usize,
) -> Vec<HistoryMessage> {
    let cutoff = if lookback_s > 0 {
        Some(now_ms.saturating_sub(lookback_s.saturating_mul(1000)))
    } else {
        None
    };
    // Within the lookback window (a missing timestamp can't be aged, so it
    // always qualifies); keep the newest `max`, oldest first.
    let kept: Vec<HistoryMessage> = entries
        .iter()
        .filter(|e| match cutoff {
            Some(c) => e.timestamp.map_or(true, |t| t >= c),
            None => true,
        })
        .cloned()
        .collect();
    let start = kept.len().saturating_sub(max.max(1));
    kept[start..].to_vec()
}

/// Milliseconds since the Unix epoch (0 on clock failure).
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Convert a rustpush `MessageInst` into an `InboundMessage`. Returns `None` for
/// non-message events (typing, delivered/read receipts, errors). Text messages
/// arrive as `Message::Message(NormalMessage)` (with their attachments extracted
/// and image/audio bytes inlined); tapback reactions arrive as
/// `Message::React(ReactMessage)` and become reaction events.
async fn to_inbound(
    inst: &MessageInst,
    registry: &Arc<Mutex<ChatRegistry>>,
    my_handles: &[String],
    conn: &APSConnection,
    history: &Mutex<HashMap<i64, VecDeque<HistoryMessage>>>,
) -> Option<InboundMessage> {
    // The conversation's stable wire identity (Apple's group GUID on the
    // wire), carried on every push that has a conversation object. DMs and
    // guid-less groups fall back to roster keying (see `conversation_key`).
    let thread_guid = inst.conversation.as_ref().and_then(|c| c.sender_guid.clone());

    let (
        text,
        reaction,
        attachments,
        participants,
        cv_name,
        reply_guid,
        event,
        group_version,
        resolved_chat_id,
        resolved_thread_guid,
    ) = match &inst.message {
            Message::Message(nm) => {
                let text = normal_message_text(nm);
                let attachments = extract_attachments(nm, conn).await;
                let conv = inst.conversation.as_ref()?;
                (
                    text,
                    None,
                    attachments,
                    conv.participants.clone(),
                    conv.cv_name.clone(),
                    nm.reply_guid.clone(),
                    None,
                    conv.group_version,
                    None,
                    None,
                )
            }
            Message::React(rm) => {
                let conv = inst.conversation.as_ref()?;
                // A reaction's "reply target" is the message it reacted to — the
                // gate's inline-reply rule then engages when someone taps back on
                // one of the bot's own messages.
                (
                    None,
                    Some(reaction_info(rm)),
                    Vec::new(),
                    conv.participants.clone(),
                    conv.cv_name.clone(),
                    Some(rm.to_uuid.clone()),
                    None,
                    conv.group_version,
                    None,
                    None,
                )
            }
            Message::Edit(e) => {
                // An edit event carries the message's *new* content as its
                // text (so a wake word in it still matches, and the agent can
                // read what it became); the reply target is the edited
                // message, so the gate engages when one of the bot's own is
                // changed. Apple gives the event only the target message's
                // guid (not the group id), so the conversation is resolved by
                // finding which chat holds that message — see
                // `event_conversation`.
                let text = e.new_parts.raw_text();
                let (resolved_chat_id, participants, cv_name, resolved_thread_guid) =
                    event_conversation(inst, &e.tuuid, history, registry)?;
                (
                    Some(text).filter(|t| !t.trim().is_empty()),
                    None,
                    Vec::new(),
                    participants,
                    cv_name,
                    Some(e.tuuid.clone()),
                    Some(MessageEventInfo {
                        kind: "edit".to_string(),
                        target_guid: e.tuuid.clone(),
                    }),
                    0, // no conversation data: version-less event
                    resolved_chat_id,
                    resolved_thread_guid,
                )
            }
            Message::Unsend(u) => {
                // An unsend event carries no content (the message is gone) —
                // the event itself is the signal. Same guid -> conversation
                // resolution as the edit arm.
                let (resolved_chat_id, participants, cv_name, resolved_thread_guid) =
                    event_conversation(inst, &u.tuuid, history, registry)?;
                (
                    None,
                    None,
                    Vec::new(),
                    participants,
                    cv_name,
                    Some(u.tuuid.clone()),
                    Some(MessageEventInfo {
                        kind: "unsend".to_string(),
                        target_guid: u.tuuid.clone(),
                    }),
                    0, // no conversation data: version-less event
                    resolved_chat_id,
                    resolved_thread_guid,
                )
            }
            Message::ChangeParticipants(cp) => {
                // Apple's ground truth for membership: the push carries the
                // group's pre-change roster (as its conversation) and the
                // complete new roster (`new_participants`, not a diff). Update
                // the registry deterministically — find the chat by the
                // pre-change roster, re-key it to the new one while keeping the
                // chat id — so it never goes stale and the next send is
                // addressed to the current members (no phantom thread).
                let pre_change = inst
                    .conversation
                    .as_ref()
                    .map(|c| c.participants.clone())
                    .unwrap_or_default();
                let participants = if cp.new_participants.is_empty() {
                    pre_change.clone()
                } else {
                    cp.new_participants.clone()
                };
                let cv_name = inst.conversation.as_ref().and_then(|c| c.cv_name.clone());
                if let Ok(mut reg) = registry.lock() {
                    reg.apply_member_change(
                        thread_guid.clone(),
                        &pre_change,
                        &participants,
                        cv_name.clone(),
                        cp.group_version,
                    );
                }
                (
                    None,
                    None,
                    Vec::new(),
                    participants,
                    cv_name,
                    None,
                    Some(MessageEventInfo {
                        kind: "members".to_string(),
                        target_guid: inst.id.clone(),
                    }),
                    cp.group_version,
                    None,
                    None,
                )
            }
            Message::RenameMessage(rn) => {
                // A rename is pure metadata: the chat's name updates in place
                // under the same id (the roster is unchanged, so the exact-key
                // path in resolve_inbound just refreshes the name). The event
                // lets agents see the group was renamed.
                let conv = inst.conversation.as_ref()?;
                (
                    None,
                    None,
                    Vec::new(),
                    conv.participants.clone(),
                    Some(rn.new_name.clone()),
                    None,
                    Some(MessageEventInfo {
                        kind: "rename".to_string(),
                        target_guid: inst.id.clone(),
                    }),
                    conv.group_version,
                    None,
                    None,
                )
            }
            _ => return None, // skip typing / receipts / errors
        };

    // The conversation's wire identity: an event resolved from history
    // carries its entry's guid; otherwise it's the push's conversation guid
    // (none for a guid-less group/DM).
    let effective_thread_guid = resolved_thread_guid.or(thread_guid);
    let is_group = participants.len() > 2;
    let key = conversation_key(&participants, effective_thread_guid.as_deref(), my_handles);
    // An event resolved directly from history (by the target message's guid)
    // already knows its chat; everything else is keyed by `resolve_inbound`.
    let chat_id = match resolved_chat_id {
        Some(id) => id,
        None => registry
            .lock()
            .ok()?
            .resolve_inbound(
                participants.clone(),
                cv_name.clone(),
                group_version,
                effective_thread_guid,
            ),
    };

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
        reply_guid,
        // Original send time (ms since epoch) from the IDS envelope — lets
        // the engagement gate skip the registration backlog. 0 means
        // "unknown" (e.g. synthetic events), so treat it as absent.
        timestamp: (inst.sent_timestamp > 0).then_some(inst.sent_timestamp),
        attachments,
        reaction,
        event,
        // Owner context is filled in by the forwarder (main.rs) once the
        // access policy is resolved; the transport doesn't know it yet.
        is_owner: false,
        owner_addresses: Vec::new(),
        // Conversation context is attached by the pump (see spawn_pump) when
        // `history.context` is on; empty here so a disabled feature costs
        // nothing.
        history: Vec::new(),
    })
}

/// Resolve the conversation an edit/unsend event belongs to. Apple's edit and
/// unsend pushes carry only the target message's guid — no participants, no
/// chat name — so resolve the conversation the way the iPhone does: an event
/// references a *message*, and the message belongs to a thread, so find which
/// chat holds that message in the shared history (the edited/unsent message is
/// already recorded there) and use that chat directly. Only when the target
/// message isn't in history (older than the context window, or a restart wiped
/// it) fall back to the push's conversation object, which the caller keys via
/// [`ChatRegistry::resolve_inbound`].
///
/// Returns `(chat_id, participants, cv_name, thread_guid)`:
/// - `chat_id` is `Some` when the conversation was resolved directly from
///   history — the caller uses it as-is; `None` when the caller should resolve
///   it from the roster/guid via `resolve_inbound`.
/// - `thread_guid` is the conversation's wire identity (Apple's `gid`), from
///   the registry entry (history path) or the conversation object (fallback),
///   so the caller can key the chat consistently.
fn event_conversation(
    inst: &MessageInst,
    target_guid: &str,
    history: &Mutex<HashMap<i64, VecDeque<HistoryMessage>>>,
    registry: &Arc<Mutex<ChatRegistry>>,
) -> Option<(Option<i64>, Vec<String>, Option<String>, Option<String>)> {
    // 1. Direct message-guid -> conversation lookup: find which chat holds the
    //    target message in the shared history, and use that chat.
    if let Some(chat_id) = history.lock().ok().and_then(|hist| {
        hist.iter()
            .find(|(_, entries)| entries.iter().any(|e| e.guid == target_guid))
            .map(|(chat_id, _)| *chat_id)
    }) {
        // Read the chat's metadata (roster/name/wire identity) back from the
        // registry. The two locks are taken one at a time (never nested). If
        // the entry is somehow missing, fall back to the conversation object.
        let (participants, cv_name, thread_guid) = registry
            .lock()
            .ok()
            .and_then(|reg| {
                reg.lookup(chat_id).map(|e| {
                    (
                        e.participants.clone(),
                        e.chat_name.clone(),
                        e.thread_guid.clone(),
                    )
                })
            })
            .or_else(|| {
                inst.conversation.as_ref().map(|conv| {
                    (
                        conv.participants.clone(),
                        conv.cv_name.clone(),
                        conv.sender_guid.clone(),
                    )
                })
            })
            .unwrap_or_default();
        return Some((Some(chat_id), participants, cv_name, thread_guid));
    }
    // 2. Fallback: the target message isn't in history — use the push's
    //    conversation object (roster/guid); the caller keys it via
    //    `resolve_inbound`.
    let conv = inst.conversation.as_ref()?;
    Some((
        None,
        conv.participants.clone(),
        conv.cv_name.clone(),
        conv.sender_guid.clone(),
    ))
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
            _ => None, // attachments etc. — carried separately as AttachmentInfo
        })
        .collect();
    if texts.is_empty() {
        None
    } else {
        Some(texts.join(""))
    }
}

/// Extract the attachment metadata of a `NormalMessage`'s parts, in message
/// order. Image/audio attachments small enough to inline (`attachment_wants_
/// data`) also get their raw bytes base64-encoded into `data_base64` — MMCS
/// attachments are downloaded here so the agent receives the actual picture;
/// a failed download degrades gracefully to metadata-only.
async fn extract_attachments(nm: &NormalMessage, conn: &APSConnection) -> Vec<AttachmentInfo> {
    let mut out = Vec::new();
    for indexed in &nm.parts.0 {
        let a = match &indexed.part {
            MessagePart::Attachment(a) => a,
            _ => continue,
        };
        let mut info = AttachmentInfo {
            mime: a.mime.clone(),
            uti: a.uti_type.clone(),
            name: (!a.name.is_empty()).then(|| a.name.clone()),
            size: a.get_size(),
            data_base64: None,
        };
        if attachment_wants_data(&info.mime) && info.size <= MAX_ATTACHMENT_DATA_BYTES {
            // `get_attachment` writes the bytes for both variants (inline data
            // directly; the biggest MMCS file for hosted ones).
            let mut bytes: Vec<u8> = Vec::new();
            match a
                .get_attachment(&conn.resource, &mut bytes, |done, total| {
                    log::debug!("attachment download {done}/{total} bytes");
                })
                .await
            {
                Ok(()) => {
                    // Uncommon image formats (HEIC/HEIF, TIFF, BMP, AVIF…)
                    // become PNG so every model can see them; metadata follows
                    // the converted bytes. A failed conversion degrades
                    // gracefully to the original bytes + mime.
                    match convert_image_to_png(&bytes, &info.mime) {
                        Some(png) => {
                            info.mime = "image/png".to_string();
                            info.uti = "public.png".to_string();
                            info.size = png.len();
                            if let Some(name) = info.name.as_mut() {
                                *name = with_extension(name, "png");
                            }
                            info.data_base64 = Some(base64_encode(&png));
                        }
                        None => info.data_base64 = Some(base64_encode(&bytes)),
                    }
                }
                Err(e) => log::warn!("attachment download failed ({}): {e}", info.mime),
            }
        }
        out.push(info);
    }
    out
}

/// Base64-encode attachment bytes for the webhook payload (standard alphabet,
/// with padding — the same encoding `data:` URLs and OpenAI-style endpoints
/// expect).
fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// Image mimes every multimodal endpoint accepts as-is; any other `image/*`
/// attachment is converted to PNG before it rides the webhook.
const UNIVERSALLY_ACCEPTED_IMAGE_MIMES: &[&str] =
    &["image/jpeg", "image/png", "image/webp", "image/gif"];

/// Convert an uncommon image format (HEIC/HEIF — the iPhone default — plus
/// TIFF, BMP, AVIF, …) to PNG so every model can see it: decode via heifer
/// (pure Rust; applies the file's rotation and ICC/Display-P3 colour), then
/// re-encode losslessly as PNG. Returns `None` when the mime is already
/// universal, isn't an image, or the bytes don't decode — the caller then
/// keeps the original bytes and mime, so a conversion failure can never lose
/// the attachment.
fn convert_image_to_png(bytes: &[u8], mime: &str) -> Option<Vec<u8>> {
    let base = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    if !base.starts_with("image/") || UNIVERSALLY_ACCEPTED_IMAGE_MIMES.contains(&base.as_str()) {
        return None;
    }
    let image = heifer::decode_srgb_rgba8(bytes, &heifer::Options::new()).ok()?;
    let png = heifer::encode_rgba8(
        image.width,
        image.height,
        &image.data,
        &heifer::EncodeOptions::new().with_codec(heifer::EncodeCodec::Png),
    )
    .ok()?;
    Some(png)
}

/// Replace a file name's extension (IMG_4730.HEIC → IMG_4730.png), so the
/// agent sees a name that matches the bytes it receives.
fn with_extension(name: &str, ext: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{}.{}", &name[..i], ext),
        _ => format!("{name}.{ext}"),
    }
}

/// Map a rustpush `ReactMessage` to the agent-facing `ReactionInfo`. The six
/// canonical tapbacks keep the agent's own reaction vocabulary; emoji tapbacks
/// pass the emoji through. `enable: false` means the reaction was *removed*
/// (un-tapback), which the agent may still want to know about.
fn reaction_info(rm: &ReactMessage) -> ReactionInfo {
    let (reaction, added) = match &rm.reaction {
        ReactMessageType::React { reaction, enable } => (
            match reaction {
                Reaction::Heart => "love",
                Reaction::Like => "like",
                Reaction::Dislike => "dislike",
                Reaction::Laugh => "laugh",
                Reaction::Emphasize => "emphasize",
                Reaction::Question => "question",
                Reaction::Emoji(e) => e.as_str(),
                Reaction::Sticker { .. } => "sticker",
            }
            .to_string(),
            *enable,
        ),
        // App-driven reactions (e.g. from a Messages extension): use the
        // extension's text payload as the reaction name when it has one.
        ReactMessageType::Extension { body, .. } => (
            body.0
                .iter()
                .find_map(|i| match &i.part {
                    MessagePart::Text(t, _) => Some(t.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| "extension".to_string()),
            true,
        ),
    };
    ReactionInfo {
        reaction,
        added,
        target_guid: rm.to_uuid.clone(),
        target_text: (!rm.to_text.is_empty()).then(|| rm.to_text.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mentions split a message's text into highlighted mention parts and
    /// plain text; a mention whose text never appears is skipped, and empty
    /// text still yields one (empty) part rather than zero.
    #[test]
    fn build_text_parts_highlights_mentions() {
        // No mentions -> one plain text part.
        let parts = build_text_parts("hey there", &[]);
        assert_eq!(parts.0.len(), 1);
        assert!(matches!(&parts.0[0].part, MessagePart::Text(t, _) if t == "hey there"));

        // With mentions -> alternating text / mention parts, the mention uri
        // derived from the address.
        let mentions = vec![
            Mention {
                text: "@John".into(),
                address: "john@example.com".into(),
            },
            Mention {
                text: "@bob".into(),
                address: "tel:+15551234567".into(),
            },
        ];
        let parts = build_text_parts("hey @John and @bob, ok?", &mentions);
        let shapes: Vec<String> = parts
            .0
            .iter()
            .map(|p| match &p.part {
                MessagePart::Text(t, _) => format!("text:{t}"),
                MessagePart::Mention(uri, t) => format!("mention:{uri}:{t}"),
                _ => "other".to_string(),
            })
            .collect();
        assert_eq!(
            shapes,
            vec![
                "text:hey ",
                "mention:mailto:john@example.com:@John",
                "text: and ",
                "mention:tel:+15551234567:@bob",
                "text:, ok?",
            ]
        );

        // A mention whose text never appears is skipped (plain text remains).
        let parts = build_text_parts(
            "hey there",
            &[Mention {
                text: "@Nobody".into(),
                address: "x@y.com".into(),
            }],
        );
        assert_eq!(parts.0.len(), 1);
        assert!(matches!(&parts.0[0].part, MessagePart::Text(t, _) if t == "hey there"));

        // Empty text with mentions -> a single (empty) part, never zero.
        let parts = build_text_parts(
            "",
            &[Mention {
                text: "@John".into(),
                address: "john@x.com".into(),
            }],
        );
        assert_eq!(parts.0.len(), 1);
    }

    /// Mention uris keep an existing scheme; bare addresses get the default
    /// scheme by shape (email -> mailto:, number -> tel:).
    #[test]
    fn mention_uri_defaults_by_address_shape() {
        assert_eq!(
            mention_uri("mailto:john@example.com"),
            "mailto:john@example.com"
        );
        assert_eq!(mention_uri("TEL:+15551234567"), "TEL:+15551234567");
        assert_eq!(mention_uri("john@example.com"), "mailto:john@example.com");
        assert_eq!(mention_uri("+15551234567"), "tel:+15551234567");
        assert_eq!(mention_uri("  jane@x.com  "), "mailto:jane@x.com");
    }

    /// Member changes compute the new participant list: additions are
    /// normalized to URI form and appended (never duplicated), removals drop
    /// matching participants — both matched format-insensitively (same
    /// `handle_key` the echo skip uses); empty entries are ignored.
    #[test]
    fn apply_member_changes_adds_and_removes_format_insensitively() {
        let current = vec![
            "mailto:alice@example.com".to_string(),
            "tel:+15551234567".to_string(),
        ];

        // Add an email and a phone number (bare form -> URI form, address
        // kept as written but trimmed), remove one.
        let out = apply_member_changes(
            &current,
            &["bob@example.com".into(), "  +1 (555) 987-6543 ".into()],
            &["alice@example.com".into()],
        );
        assert_eq!(
            out,
            vec![
                "tel:+15551234567".to_string(),
                "mailto:bob@example.com".to_string(),
                "tel:+1 (555) 987-6543".to_string(),
            ]
        );

        // Removal matches regardless of format/case (`JOHN@example.com` drops
        // the `mailto:john@example.com` participant); a subsequent add of the
        // same person normalizes to URI form, keeping the casing as written.
        let out = apply_member_changes(
            &["mailto:john@example.com".to_string(), "tel:+15550001111".to_string()],
            &["john@EXAMPLE.com".into()],
            &["JOHN@example.com ".into()],
        );
        assert_eq!(
            out,
            vec![
                "tel:+15550001111".to_string(),
                "mailto:john@EXAMPLE.com".to_string(),
            ]
        );

        // Phone-format variants key identically: `+15550001111` removes
        // `tel:15550001111` (scheme stripped, punctuation/dots ignored).
        let out = apply_member_changes(
            &["tel:15550001111".to_string()],
            &[],
            &["+1 (555) 000-1111".into()],
        );
        assert!(out.is_empty(), "phone variants must match: {out:?}");

        // Empty entries are ignored; removing someone absent is a no-op.
        let out = apply_member_changes(&current, &["".to_string(), "  ".to_string()], &["nobody@x.com".into()]);
        assert_eq!(out, current);
    }

    /// Edit/unsend pushes arrive without conversation data (Apple's payload
    /// carries only the target guid): the chat is resolved by finding the
    /// target in the shared history; an unfindable guid drops the event.
    #[test]
    fn event_conversation_resolves_chat_without_conversation_data() {
        let unsend = MessageInst {
            id: "PUSH-1".into(),
            sender: Some("tel:+16143183638".into()),
            conversation: None, // what Apple's edit/unsend pushes actually carry
            message: Message::Unsend(UnsendMessage {
                tuuid: "MSG-GUID".into(),
                edit_part: 0,
            }),
            sent_timestamp: 0,
            target: None,
            send_delivered: false,
            verification_failed: false,
            certified_context: None,
        };
        let registry = Arc::new(Mutex::new(ChatRegistry::new()));
        let chat_id = registry.lock().unwrap().identify(
            "group:a,b,c".into(),
            vec!["a".into(), "b".into(), "c".into()],
            Some("The Group".into()),
        );
        let history = Mutex::new(HashMap::new());
        history.lock().unwrap().insert(
            chat_id,
            VecDeque::from([HistoryMessage {
                sender: None,
                text: None,
                guid: "MSG-GUID".into(),
                timestamp: None,
                is_from_me: false,
                attachments: Vec::new(),
                reaction: None,
                event: None,
            }]),
        );

        // Guid found in history -> the chat is resolved directly by the target
        // message's guid (not by recomputing its roster), with its real
        // participants and name.
        let (resolved_id, participants, name, _thread_guid) =
            event_conversation(&unsend, "MSG-GUID", &history, &registry).unwrap();
        assert_eq!(resolved_id, Some(chat_id), "resolved straight from the guid");
        assert_eq!(participants, vec!["a", "b", "c"]);
        assert_eq!(name.as_deref(), Some("The Group"));

        // Unknown guid -> dropped: the push carries nothing to attribute it to.
        assert!(event_conversation(&unsend, "OLD-GUID", &history, &registry).is_none());
    }

    /// The common case: an established gid-keyed group receives an unsend
    /// event that carries only the target message's guid (no conversation
    /// object). The conversation is resolved by finding which chat holds that
    /// message — not by recomputing its roster — so the event lands on the
    /// group's existing chat id, and the entry's wire identity comes back with
    /// it (so the caller keys the chat consistently).
    #[test]
    fn event_conversation_resolves_gid_keyed_group_by_message_guid() {
        let registry = Arc::new(Mutex::new(ChatRegistry::new()));
        // An established group, keyed on Apple's stable wire GUID.
        let chat_id = registry.lock().unwrap().resolve_inbound(
            vec!["a@x.com".into(), "b@x.com".into(), "c@x.com".into()],
            Some("Team".into()),
            7,
            Some("GROUP-GUID".into()),
        );
        let history = Mutex::new(HashMap::new());
        history.lock().unwrap().insert(
            chat_id,
            VecDeque::from([HistoryMessage {
                sender: None,
                text: None,
                guid: "THE-MESSAGE".into(),
                timestamp: None,
                is_from_me: false,
                attachments: Vec::new(),
                reaction: None,
                event: None,
            }]),
        );
        // An unsend push with no conversation object — only the message guid.
        let unsend = MessageInst {
            id: "PUSH-2".into(),
            sender: Some("tel:+16143183638".into()),
            conversation: None,
            message: Message::Unsend(UnsendMessage {
                tuuid: "THE-MESSAGE".into(),
                edit_part: 0,
            }),
            sent_timestamp: 0,
            target: None,
            send_delivered: false,
            verification_failed: false,
            certified_context: None,
        };
        let (resolved_id, participants, name, thread_guid) =
            event_conversation(&unsend, "THE-MESSAGE", &history, &registry).unwrap();
        assert_eq!(resolved_id, Some(chat_id), "resolved straight from the guid");
        assert_eq!(participants, vec!["a@x.com", "b@x.com", "c@x.com"]);
        assert_eq!(name.as_deref(), Some("Team"));
        assert_eq!(
            thread_guid.as_deref(),
            Some("GROUP-GUID"),
            "the wire identity comes from the entry"
        );
    }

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

    /// Uncommon image formats convert to PNG (round-tripped through heifer's
    /// own HEIC encoder: encode a small gradient as HEIC, convert, and check
    /// the PNG magic), while universally accepted mimes and non-image
    /// attachments pass through untouched.
    #[test]
    fn convert_image_to_png_roundtrips_uncommon_formats() {
        // A small 16x16 RGB gradient — encoded as HEIC by heifer itself…
        let (w, h) = (16u32, 16u32);
        let rgb: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let x = (i % w) as u8;
                let y = (i / w) as u8;
                vec![x.saturating_mul(8), y.saturating_mul(8), 128]
            })
            .collect();
        let heic = heifer::encode_rgb8(w, h, &rgb, &heifer::EncodeOptions::default())
            .expect("heifer encodes its own HEIC test fixture");

        // HEIC → PNG.
        let png =
            convert_image_to_png(&heic, "image/heic").expect("HEIC must convert to PNG");
        assert!(
            png.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            "must be PNG bytes"
        );

        // Universally accepted formats pass through (None = keep original).
        assert!(convert_image_to_png(&heic, "image/jpeg").is_none());
        assert!(convert_image_to_png(&heic, "image/png").is_none());
        // Non-image attachments have nothing to convert.
        assert!(convert_image_to_png(&heic, "audio/m4a").is_none());
        // Mimes with parameters are normalized before the check.
        assert!(convert_image_to_png(&heic, "image/heic; charset=binary").is_some());
    }

    /// File names follow the converted bytes (IMG_4730.HEIC → IMG_4730.png);
    /// a name without an extension gets `.png` appended.
    #[test]
    fn with_extension_renames_to_the_converted_format() {
        assert_eq!(with_extension("IMG_4730.HEIC", "png"), "IMG_4730.png");
        assert_eq!(with_extension("photo", "png"), "photo.png");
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

    /// `identify` is idempotent for the same key (metadata refreshes, the id
    /// holds) and mints a new id for a different conversation. Membership
    /// changes that must keep the id go through `apply_member_change` (c=190).
    #[test]
    fn identify_reuses_the_id_for_the_same_key() {
        let mut reg = ChatRegistry::new();
        let group = vec![
            "alice@x.com".to_string(),
            "bob@x.com".to_string(),
            "carol@x.com".to_string(),
            "dave@x.com".to_string(),
        ];
        let gid = reg.identify(chat_key(&group), group.clone(), Some("Team".into()));
        assert_eq!(reg.entries.len(), 1);

        // Same conversation, renamed: the id holds, the name refreshes.
        let again = reg.identify(chat_key(&group), group.clone(), Some("Team Renamed".into()));
        assert_eq!(again, gid, "the same key must reuse the chat id");
        assert_eq!(reg.entries.len(), 1);
        assert_eq!(reg.lookup(gid).unwrap().chat_name.as_deref(), Some("Team Renamed"));

        // A different conversation mints its own id — no merging, no guessing.
        let other = vec!["x@y.com", "y@y.com", "z@y.com"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        let oid = reg.identify(chat_key(&other), other, None);
        assert_ne!(oid, gid, "a different conversation must get its own id");
        assert_eq!(reg.entries.len(), 2);

        // The group version belongs to the conversation, not to a push.
        let v = reg.bump_group_version(gid);
        assert_eq!(v, 1);
        assert_eq!(reg.lookup(gid).unwrap().group_version, 1);
    }

    /// A membership-change push (c=190) carries Apple's ground-truth rosters:
    /// the pre-change list (to find the chat) and the complete new list. The
    /// chat is re-keyed to the new membership while keeping its id (no phantom
    /// split), and the membership counter adopts Apple's version (never
    /// backwards) — even for a large change the overlap heuristic would split.
    #[test]
    fn membership_change_push_rekeys_chat_without_splitting() {
        let mut reg = ChatRegistry::new();
        let group = vec![
            "alice@x.com".to_string(),
            "bob@x.com".to_string(),
            "carol@x.com".to_string(),
            "bort@x.com".to_string(),
        ];
        let gid = reg.identify(chat_key(&group), group.clone(), Some("Team".into()));
        assert_eq!(reg.entries.len(), 1);

        // Apple pushes a change (a "grok"-style removal): carol is out, dave
        // is in, under membership version 3. The arm finds the chat by the
        // pre-change roster and re-keys it to the new one.
        let new_roster = vec![
            "alice@x.com".to_string(),
            "bob@x.com".to_string(),
            "dave@x.com".to_string(),
            "bort@x.com".to_string(),
        ];
        let id = reg.apply_member_change(None, &group, &new_roster, Some("Team".into()), 3);
        assert_eq!(id, gid, "a member change must keep the chat id (no phantom thread)");
        assert_eq!(
            reg.entries.len(),
            1,
            "a member change must not split the chat into two entries"
        );
        let entry = reg.lookup(gid).unwrap();
        assert_eq!(entry.participants, new_roster, "registry adopts the new roster");
        assert_eq!(entry.group_version, 3, "counter adopts the version from the push");
        // Re-keyed under the new roster's key; the old one is gone (not a dup).
        assert!(reg.entries.contains_key(&chat_key(&new_roster)));
        assert!(!reg.entries.contains_key(&chat_key(&group)));

        // A change that barely overlaps the old roster still keeps the id
        // (the pre-change roster is what finds the chat, not the overlap).
        let reshuffled = vec![
            "alice@x.com".to_string(),
            "erin@x.com".to_string(),
            "frank@x.com".to_string(),
            "bort@x.com".to_string(),
        ];
        let id2 = reg.apply_member_change(None, &new_roster, &reshuffled, None, 4);
        assert_eq!(id2, gid, "a large change must still keep the chat id");
        assert_eq!(reg.entries.len(), 1, "a large change must not split the chat");
        assert_eq!(reg.lookup(gid).unwrap().participants, reshuffled);
        assert_eq!(reg.lookup(gid).unwrap().group_version, 4);
    }

    /// When a membership change re-keys a chat onto a roster whose canonical key
    /// is *already held by another chat*, the two have converged on the same
    /// member set. The fold must keep the lower (older, more canonical) id,
    /// adopt the fresher roster + counter, and take the pushed name only when
    /// the change carried one — never a silent overwrite, and the retired id is
    /// not reused.
    #[test]
    fn member_change_folds_on_roster_collision() {
        let mut reg = ChatRegistry::new();
        // Two distinct chats: an established 3-person group, and a 4-person
        // group that shares all of its members plus one.
        let established = vec![
            "alice@x.com".to_string(),
            "bob@x.com".to_string(),
            "carol@x.com".to_string(),
        ];
        let gid1 = reg.identify(chat_key(&established), established.clone(), Some("Alpha".into()));
        let bigger = vec![
            "alice@x.com".to_string(),
            "bob@x.com".to_string(),
            "carol@x.com".to_string(),
            "dave@x.com".to_string(),
        ];
        let gid2 = reg.identify(chat_key(&bigger), bigger.clone(), None);
        assert_ne!(gid1, gid2, "two distinct rosters start as two chats");
        assert_eq!(reg.entries.len(), 2);

        // The 4-person group loses dave, converging onto the established
        // group's exact roster/key. apply_member_change must fold, not clobber.
        let converged = vec![
            "alice@x.com".to_string(),
            "bob@x.com".to_string(),
            "carol@x.com".to_string(),
        ];
        let id = reg.apply_member_change(None, &bigger, &converged, Some("Beta".into()), 7);

        // The lower (older) id survives the fold; the other is retired.
        assert_eq!(id, gid1.min(gid2), "the lower id survives a roster collision");
        assert_eq!(reg.entries.len(), 1, "converging chats fold into one entry");
        let entry = reg.lookup(id).unwrap();
        assert_eq!(entry.participants, converged, "survivor holds the new roster");
        assert_eq!(entry.group_version, 7, "counter adopts the newer push");
        assert_eq!(
            entry.chat_name.as_deref(),
            Some("Beta"),
            "pushed name adopted when the change carried one"
        );
        // The retired id is gone — not reused, not left dangling.
        assert!(reg.lookup(gid1.max(gid2)).is_none(), "the retired id is gone");
    }

    /// The cider-initiated mirror of the c=190 arm: after cider adds or removes
    /// a member (`manage_members`), `set_participants` updates the *same*
    /// chat's info — the id holds, the entry is re-keyed to the new
    /// membership, and the bumped group version and name survive — so the next
    /// inbound message for that chat hits the existing entry instead of
    /// minting a duplicate.
    #[test]
    fn set_participants_rekeys_to_the_new_roster() {
        let mut reg = ChatRegistry::new();
        let group = vec![
            "alice@x.com".to_string(),
            "bob@x.com".to_string(),
            "carol@x.com".to_string(),
        ];
        let gid = reg.identify(chat_key(&group), group.clone(), Some("Team".into()));
        // Bump the version the way manage_members does before the send.
        reg.bump_group_version(gid);

        // Cider swaps carol for dave: the roster updates in place.
        let new_roster = vec![
            "alice@x.com".to_string(),
            "bob@x.com".to_string(),
            "dave@x.com".to_string(),
        ];
        reg.set_participants(gid, new_roster.clone());

        assert_eq!(reg.entries.len(), 1, "a member change must not split the chat");
        assert!(
            reg.entries.contains_key(&chat_key(&new_roster)),
            "re-keyed to the new roster"
        );
        assert!(!reg.entries.contains_key(&chat_key(&group)), "stale key removed");
        let entry = reg.lookup(gid).unwrap();
        assert_eq!(entry.participants, new_roster, "the registry reflects the change");
        assert_eq!(entry.group_version, 1, "the bumped version survives the re-key");
        assert_eq!(entry.chat_name.as_deref(), Some("Team"), "the name survives");

        // The next inbound message for the new roster hits this entry — same id.
        assert_eq!(reg.identify(chat_key(&new_roster), new_roster, None), gid);
        assert_eq!(reg.entries.len(), 1, "no duplicate after the change");
    }

    /// The auto-rejoin decision: a membership roster that excludes every one of
    /// the bot's handles needs a rejoin (target = the roster plus the bot's
    /// sender handle); a roster that already includes the bot — under any of its
    /// handles, format-insensitive — needs none.
    #[test]
    fn rejoin_roster_adds_the_bot_only_when_removed() {
        let handles = vec!["mailto:bort@johnpoole.us".to_string()];
        let roster_no_bot =
            vec!["tel:+16143183638".to_string(), "tel:+16144011706".to_string()];
        // Bot absent -> rejoin with the bot added.
        let target = rejoin_roster(&roster_no_bot, &handles).expect("removed bot must rejoin");
        assert_eq!(target.len(), 3);
        assert!(target.contains(&"mailto:bort@johnpoole.us".to_string()));
        // Bot present (exact) -> no rejoin.
        let roster_with_bot = vec![
            "mailto:bort@johnpoole.us".to_string(),
            "tel:+16143183638".to_string(),
        ];
        assert!(rejoin_roster(&roster_with_bot, &handles).is_none());
        // Bot present under a different format -> still no rejoin (no spurious
        // re-add from URI-scheme drift).
        let roster_alt_format =
            vec!["bort@johnpoole.us".to_string(), "tel:+16143183638".to_string()];
        assert!(
            rejoin_roster(&roster_alt_format, &handles).is_none(),
            "format drift must not trigger a spurious rejoin"
        );
        // No sender handle -> nothing to rejoin with.
        assert!(rejoin_roster(&roster_no_bot, &[]).is_none());
    }

    /// Roster canonicalization is what makes chat identity deterministic: the
    /// same logical membership — however Apple spelled or ordered that push's
    /// participant list — reduces to one key. Emails normalize to
    /// `mailto:<lowercased>`, phone numbers to `tel:+<digits>`, duplicates
    /// collapse, and order is fixed by sorting.
    #[test]
    fn canonicalize_roster_to_deterministic_key() {
        // Same people, different spellings / order / dupes -> one canonical key.
        let noisy = vec![
            "tel:+16143183638".to_string(),
            "mailto:Bort@johnpoole.us".to_string(),
            "tel:16144011706".to_string(), // missing the +
            "tel:+16143183638".to_string(), // duplicate owner
        ];
        let clean = vec![
            "mailto:bort@johnpoole.us".to_string(),
            "tel:+16143183638".to_string(),
            "tel:+16144011706".to_string(),
        ];
        assert_eq!(
            chat_key(&noisy),
            chat_key(&clean),
            "representation noise must not change the key"
        );
        // The canonical form is sorted + de-duped.
        assert_eq!(
            canonical_participants(&noisy),
            vec![
                "mailto:bort@johnpoole.us".to_string(),
                "tel:+16143183638".to_string(),
                "tel:+16144011706".to_string(),
            ]
        );
        // Bare handles and formatting variants collapse to the same URI.
        assert_eq!(canonical_handle("+1 (614) 401-1706"), "tel:+16144011706");
        assert_eq!(canonical_handle("Bob@Example.COM"), "mailto:bob@example.com");
        assert_eq!(
            canonical_handle("mailto:Bob@Example.com"),
            "mailto:bob@example.com"
        );
        assert_eq!(canonical_handle("tel:+16144011706"), "tel:+16144011706");
        // Empty entries are dropped.
        assert_eq!(
            canonical_participants(&["".to_string(), "  ".to_string(), "a@b.com".to_string()]),
            vec!["mailto:a@b.com".to_string()]
        );
    }

    /// `resolve_inbound` is the deterministic identity rule for inbound pushes:
    /// the chat id is assigned once and never re-derived from the roster. A
    /// guid-bearing group keeps that id as its roster rides along a normal
    /// message (an add or remove with no clean c=190) — the roster and version
    /// are metadata updated in place beneath the fixed `gid:` identity, so no
    /// phantom duplicate ever appears.
    #[test]
    fn resolve_inbound_rides_along_membership_changes() {
        let mut reg = ChatRegistry::new();
        let guid = "GUID-RIDE".to_string();
        // A guid-bearing group at version 109.
        let v109 = vec![
            "mailto:owner@x.com".to_string(),
            "mailto:bort@x.com".to_string(),
            "tel:+15550001111".to_string(),
        ];
        let gid = reg.resolve_inbound(v109.clone(), Some("W.G.T.L. II".into()), 109, Some(guid.clone()));
        assert_eq!(reg.entries.len(), 1);

        // Rides along a normal message (no c=190): someone is ADDED, version
        // bumps to 110. The `gid:` key is stable -> same chat, roster + version
        // updated in place.
        let v110 = {
            let mut r = v109.clone();
            r.push("tel:+15550002222".to_string());
            r
        };
        let id = reg.resolve_inbound(v110.clone(), Some("W.G.T.L. II".into()), 110, Some(guid.clone()));
        assert_eq!(id, gid, "a rides-along add must keep the chat id");
        assert_eq!(reg.entries.len(), 1, "no phantom duplicate");
        let entry = reg.lookup(gid).unwrap();
        assert_eq!(entry.participants, v110, "roster adopts the new members in place");
        assert_eq!(entry.group_version, 110, "version adopts Apple's pv");

        // Rides along a REMOVAL, version 111: same chat, id holds.
        let v111 = vec![
            "mailto:owner@x.com".to_string(),
            "mailto:bort@x.com".to_string(),
            "tel:+15550002222".to_string(),
        ]; // dropped 1111
        let id = reg.resolve_inbound(v111.clone(), Some("W.G.T.L. II".into()), 111, Some(guid.clone()));
        assert_eq!(id, gid, "a rides-along removal must keep the chat id");
        assert_eq!(reg.entries.len(), 1);
        assert_eq!(reg.lookup(gid).unwrap().participants, v111);
        assert_eq!(reg.lookup(gid).unwrap().group_version, 111);
    }

    /// A stale redelivery (older version, older roster) still routes to the
    /// chat but must NOT roll the roster or version backwards.
    #[test]
    fn resolve_inbound_ignores_stale_version() {
        let mut reg = ChatRegistry::new();
        let guid = "GUID-STALE".to_string();
        let fresh = vec![
            "mailto:a@x.com".to_string(),
            "mailto:b@x.com".to_string(),
            "mailto:c@x.com".to_string(),
        ];
        let gid = reg.resolve_inbound(fresh.clone(), Some("Team".into()), 112, Some(guid.clone()));
        // A stale redelivery of the SAME conversation (same guid -> same
        // identity key): an older roster, an older version…
        let stale = vec![
            "mailto:a@x.com".to_string(),
            "mailto:b@x.com".to_string(),
            "tel:+15550009999".to_string(),
        ];
        let id = reg.resolve_inbound(stale, Some("Team".into()), 109, Some(guid));
        assert_eq!(id, gid, "a stale push still routes to the chat");
        // …but the fresher state is kept (no rollback).
        let entry = reg.lookup(gid).unwrap();
        assert_eq!(entry.participants, fresh, "stale roster must not roll back");
        assert_eq!(entry.group_version, 112, "stale version must not roll back");
    }

    /// A group carrying Apple's stable GUID is keyed by that GUID (`gid:`), so
    /// its id and key never move as membership changes — the roster, name, and
    /// version are metadata beneath the conversation's fixed identity (exactly
    /// how the iPhone keeps one Messages row stable as members join and leave).
    #[test]
    fn resolve_inbound_keys_group_on_wire_guid() {
        let mut reg = ChatRegistry::new();
        let guid = "GUID-AAAA".to_string();
        let roster = vec![
            "mailto:a@x.com".to_string(),
            "mailto:b@x.com".to_string(),
            "mailto:c@x.com".to_string(),
        ];
        // First push: the group is keyed by its GUID, not its roster.
        let gid = reg.resolve_inbound(roster.clone(), Some("Team".into()), 1, Some(guid.clone()));
        assert_eq!(reg.entries.len(), 1);
        assert!(
            reg.entries.contains_key(&format!("gid:{guid}")),
            "a guid-bearing group is keyed by its wire GUID"
        );
        let entry = reg.lookup(gid).unwrap();
        assert_eq!(
            entry.thread_guid.as_deref(),
            Some(guid.as_str()),
            "the GUID is recorded"
        );

        // A membership change (a member added) keeps the same id AND the same
        // `gid:` key — the roster moves in place, the identity never re-keys.
        let bigger = {
            let mut r = roster.clone();
            r.push("mailto:d@x.com".to_string());
            r
        };
        let id = reg.resolve_inbound(bigger.clone(), Some("Team".into()), 2, Some(guid.clone()));
        assert_eq!(
            id, gid,
            "a guid-bearing group keeps its id across membership changes"
        );
        assert_eq!(reg.entries.len(), 1, "no phantom duplicate");
        assert!(
            reg.entries.contains_key(&format!("gid:{guid}")),
            "the key stays `gid:` — identity never re-keys on membership drift"
        );
        let entry = reg.lookup(gid).unwrap();
        assert_eq!(entry.participants, bigger, "roster adopts the new members in place");
        assert_eq!(entry.group_version, 2, "version adopts Apple's pv");
    }

    /// The first GUID sighting of a roster-keyed chat (one created before the
    /// wire identity was known, or from a guid-less push) migrates it onto its
    /// `gid:` key — keeping the id — rather than minting a duplicate.
    #[test]
    fn resolve_inbound_migrates_roster_keyed_group_on_first_guid() {
        let mut reg = ChatRegistry::new();
        // A group created without a GUID (roster-keyed).
        let roster = vec![
            "mailto:a@x.com".to_string(),
            "mailto:b@x.com".to_string(),
            "mailto:c@x.com".to_string(),
        ];
        let gid = reg.resolve_inbound(roster.clone(), Some("Team".into()), 1, None);
        assert!(
            reg.entries.contains_key(&chat_key(&roster)),
            "starts roster-keyed"
        );

        // The same group, now carrying its wire GUID and an unchanged roster:
        // it must migrate to `gid:` keeping the id (not mint a second chat).
        let guid = "GUID-BBBB".to_string();
        let id = reg.resolve_inbound(roster.clone(), Some("Team".into()), 1, Some(guid.clone()));
        assert_eq!(
            id, gid,
            "the first GUID sighting keeps the chat id (migration, not duplicate)"
        );
        assert_eq!(reg.entries.len(), 1, "migration must not split the chat");
        assert!(
            reg.entries.contains_key(&format!("gid:{guid}")),
            "migrated onto its `gid:` key"
        );
        assert!(
            !reg.entries.contains_key(&chat_key(&roster)),
            "stale roster key removed"
        );
        let entry = reg.lookup(gid).unwrap();
        assert_eq!(
            entry.thread_guid.as_deref(),
            Some(guid.as_str()),
            "the GUID is back-filled"
        );
    }

    /// A guid-less group push — e.g. an edit/unsend event that carries no
    /// conversation object (only the target message's guid) — still matches the
    /// conversation it belongs to: the exact-roster match refreshes the
    /// gid-keyed entry in place instead of minting a duplicate.
    #[test]
    fn resolve_inbound_guidless_event_matches_gid_keyed_group() {
        let mut reg = ChatRegistry::new();
        let guid = "GUID-EVENT".to_string();
        let roster = vec![
            "mailto:a@x.com".to_string(),
            "mailto:b@x.com".to_string(),
            "mailto:c@x.com".to_string(),
        ];
        // The group is established by a regular push carrying its guid.
        let gid = reg.resolve_inbound(roster.clone(), Some("Team".into()), 112, Some(guid.clone()));
        assert_eq!(reg.entries.len(), 1);

        // A guid-less, version-less event push (the edit/unsend shape): same
        // members — it must refresh the existing entry, not mint a duplicate.
        let id = reg.resolve_inbound(roster.clone(), Some("Team".into()), 0, None);
        assert_eq!(
            id, gid,
            "a guid-less event push belongs to the same chat"
        );
        assert_eq!(reg.entries.len(), 1, "no phantom duplicate");
        assert!(
            reg.entries.contains_key(&format!("gid:{guid}")),
            "the entry stays under its `gid:` key"
        );
        let entry = reg.lookup(gid).unwrap();
        assert_eq!(
            entry.group_version, 112,
            "the version-less push does not roll the counter back"
        );
        assert_eq!(
            entry.thread_guid.as_deref(),
            Some(guid.as_str()),
            "the wire identity is kept"
        );
    }

    /// A c=190 membership change for a guid-bearing group updates the entry in
    /// place under its `gid:` key — the identity never re-keys as members come
    /// and go (the iPhone's one-stable-Messages-row behavior).
    #[test]
    fn apply_member_change_keys_guid_group_in_place() {
        let mut reg = ChatRegistry::new();
        let guid = "GUID-CCCC".to_string();
        let pre = vec![
            "mailto:a@x.com".to_string(),
            "mailto:b@x.com".to_string(),
            "mailto:c@x.com".to_string(),
        ];
        // Establish the group from a normal message push (keyed by its GUID).
        let gid = reg.resolve_inbound(pre.clone(), Some("Team".into()), 1, Some(guid.clone()));
        assert!(reg.entries.contains_key(&format!("gid:{guid}")));

        // A c=190 membership change: carol out, dave in. The id and `gid:` key
        // hold; only the roster/name/version metadata moves in place.
        let post = vec![
            "mailto:a@x.com".to_string(),
            "mailto:b@x.com".to_string(),
            "mailto:d@x.com".to_string(),
        ];
        let id = reg.apply_member_change(
            Some(guid.clone()),
            &pre,
            &post,
            Some("Team Renamed".into()),
            5,
        );
        assert_eq!(
            id, gid,
            "a guid-bearing group keeps its id across membership changes"
        );
        assert_eq!(reg.entries.len(), 1, "no phantom duplicate");
        assert!(
            reg.entries.contains_key(&format!("gid:{guid}")),
            "the `gid:` key never moves as membership changes"
        );
        let entry = reg.lookup(gid).unwrap();
        assert_eq!(entry.participants, post, "roster adopts the change in place");
        assert_eq!(entry.group_version, 5, "version adopts the push");
        assert_eq!(
            entry.chat_name.as_deref(),
            Some("Team Renamed"),
            "name adopts the push"
        );
    }

    /// A DM's identity is the *other* party, not the pair: the bot's own handles
    /// are excluded from the key, so the chat is `dm:<other>` and stays stable
    /// no matter how the roster is spelled. (Apple reuses one `gid` across
    /// unrelated 1:1 chats, so the DM key ignores the wire GUID.)
    #[test]
    fn dm_keyed_on_the_other_party() {
        let mut reg = ChatRegistry::new();
        reg.set_self_handles(vec!["mailto:bort@johnpoole.us".to_string()]);
        // A DM: the bot plus one other party.
        let roster = vec!["mailto:bort@johnpoole.us".to_string(), "dave@x.com".to_string()];
        let gid = reg.resolve_inbound(roster, Some("Dave".into()), 0, None);
        assert_eq!(reg.entries.len(), 1);
        // Keyed on the other party alone — the bot's handle is excluded.
        assert!(
            reg.entries.contains_key("dm:mailto:dave@x.com"),
            "a DM is keyed on the other party, not the bot-inclusive pair"
        );
        let entry = reg.lookup(gid).unwrap();
        assert_eq!(
            entry.participants.len(),
            2,
            "the roster is still metadata (bot + other party)"
        );

        // The same DM with the bot's handle spelled differently still keys on
        // the other party — format drift must not move the key or split it.
        let gid2 = reg.resolve_inbound(
            vec!["bort@johnpoole.us".to_string(), "dave@x.com".to_string()],
            Some("Dave".into()),
            0,
            None,
        );
        assert_eq!(gid2, gid, "format drift must not split the DM");
        assert_eq!(reg.entries.len(), 1, "no phantom duplicate DM");
    }

    /// A registry written by an older key scheme upgrades cleanly on load:
    /// entries re-key to their canonical form (ids and metadata preserved,
    /// duplicates collapsed) without moving any chat id.
    #[test]
    fn migrate_keys_rekeys_legacy_registry_preserving_ids() {
        let mut reg = ChatRegistry::new();
        // Legacy (pre-canonicalization) key: raw, order-dependent.
        reg.entries.insert(
            "group:carol@x.com,alice@x.com,bob@x.com".into(),
            ChatEntry {
                chat_id: 7,
                participants: vec![
                    "carol@x.com".into(),
                    "alice@x.com".into(),
                    "bob@x.com".into(),
                ],
                chat_name: Some("Team".into()),
                group_version: 3,
                thread_guid: None,
            },
        );
        reg.next_id = 8;
        reg.migrate_keys();
        let canonical = chat_key(&[
            "alice@x.com".to_string(),
            "bob@x.com".to_string(),
            "carol@x.com".to_string(),
        ]);
        assert!(
            reg.entries.contains_key(&canonical),
            "legacy key migrated to canonical"
        );
        let entry = reg.lookup(7).unwrap();
        assert_eq!(entry.chat_name.as_deref(), Some("Team"), "metadata survives");
        assert_eq!(entry.group_version, 3);
        assert_eq!(reg.next_id, 8, "ids never move");

        // Collision: two legacy entries that canonicalize to the same key are
        // the same conversation — the lower id wins, the other is dropped.
        let mut reg2 = ChatRegistry::new();
        reg2.entries.insert(
            "group:z@x.com,y@x.com,x@x.com".into(),
            ChatEntry { chat_id: 1, participants: vec!["z@x.com".into(), "y@x.com".into(), "x@x.com".into()], chat_name: None, group_version: 0, thread_guid: None },
        );
        reg2.entries.insert(
            "group:x@x.com,y@x.com,z@x.com".into(),
            ChatEntry { chat_id: 2, participants: vec!["x@x.com".into(), "y@x.com".into(), "z@x.com".into()], chat_name: None, group_version: 0, thread_guid: None },
        );
        reg2.next_id = 3;
        reg2.migrate_keys();
        assert_eq!(reg2.entries.len(), 1, "canonical duplicates collapse to one entry");
        assert_eq!(
            reg2.entries.values().next().unwrap().chat_id,
            1,
            "the lower id wins"
        );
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

    /// Decision 2 of the resume flow: the session is only valid for the machine
    /// it was issued for, so a changed (or unrecorded) machine binding reads as
    /// "re-bind." Two reads of the same machine agree; a re-provisioned machine
    /// (different `mid`) or a missing binding reads as changed.
    #[test]
    fn machine_change_detects_reprovision_and_missing_binding() {
        // Same machine → unchanged (resume proceeds to the PET check).
        assert!(machine_unchanged(Some("mid-aaa"), Some("mid-aaa")));
        // Re-provisioned machine → changed (re-bind the session).
        assert!(!machine_unchanged(Some("mid-aaa"), Some("mid-bbb")));
        // No recorded binding (legacy session) → changed (re-bind, then record).
        assert!(!machine_unchanged(None, Some("mid-aaa")));
        // Machine can't be read → changed (safe side of the invariant).
        assert!(!machine_unchanged(Some("mid-aaa"), None));
        // Neither side known → changed.
        assert!(!machine_unchanged(None, None));
    }

    /// The resume fast-path is only as good as the session persistence behind
    /// it: `save_persisted_account` → `load_persisted_account` must round-trip
    /// the account context (username, ADSID, DSID, hashed password, session
    /// material, machine binding) so a restart can reuse the session instead of
    /// discarding it.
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
        // Session material for the lightweight apptokens refresh path must
        // survive the round trip too, or a restart would fall back to a full
        // SRP re-login (and possibly a 2FA prompt).
        data.sk = (0..32u8).collect();
        data.session_cookie = vec![0xc0, 0xff, 0xee, 0x01];
        data.gs_idms_token = "gs-idms-session-token".to_string();
        // The machine binding (which anisette machine the session was issued
        // for) must survive the round trip too, or the resume flow would treat
        // every restart as a machine change and needlessly re-bind.
        data.machine_id = Some("mid-abc123".to_string());

        save_persisted_account(&path, &data).expect("save should succeed");
        let loaded = load_persisted_account(&path).expect("session should reload");

        assert_eq!(loaded.username, data.username);
        assert_eq!(loaded.adsid, data.adsid);
        assert_eq!(loaded.dsid, data.dsid);
        assert_eq!(loaded.hashed_password, data.hashed_password);
        assert_eq!(loaded.sk, data.sk);
        assert_eq!(loaded.session_cookie, data.session_cookie);
        assert_eq!(loaded.gs_idms_token, data.gs_idms_token);
        assert_eq!(loaded.machine_id, data.machine_id);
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

    /// An account.plist written before the session-material fields existed
    /// (the upgrade path for every already-running cider install) must still
    /// load: the new `sk` / `session_cookie` / `gs_idms_token` keys are
    /// serde-defaulted, so a legacy plist deserializes with empty session
    /// material — the refresh path then falls back to a full silent re-login
    /// (which repopulates the fields) instead of failing the resume.
    #[test]
    fn persisted_account_legacy_plist_loads_with_session_defaults() {
        let dir =
            std::env::temp_dir().join(format!("cider-acct-legacy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("account.plist");

        // Legacy format: every pre-session-material field, none of the new ones.
        let legacy = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>username</key>
	<string>legacy@icloud.com</string>
	<key>first_name</key>
	<string>Legacy</string>
	<key>last_name</key>
	<string>User</string>
	<key>hashed_password</key>
	<data>aGVsbG8=</data>
	<key>postdata_done</key>
	<true/>
	<key>tokens</key>
	<dict/>
	<key>adsid</key>
	<string>111</string>
	<key>dsid</key>
	<integer>222</integer>
	<key>acname</key>
	<string>legacy@icloud.com</string>
</dict>
</plist>
"#;
        std::fs::write(&path, legacy).unwrap();

        let loaded = load_persisted_account(&path).expect("legacy plist should load");
        assert_eq!(loaded.username, "legacy@icloud.com");
        assert_eq!(loaded.adsid, "111");
        assert_eq!(loaded.dsid, 222);
        // Missing session-material keys default to empty rather than failing.
        assert!(loaded.sk.is_empty());
        assert!(loaded.session_cookie.is_empty());
        assert!(loaded.gs_idms_token.is_empty());
        // The machine-binding key is serde-defaulted too: a legacy plist loads
        // with no recorded binding, so the first resume re-binds (and records
        // it) rather than failing.
        assert_eq!(loaded.machine_id, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The 2FA code is sanitized to exactly 6 ASCII digits before it reaches
    /// Apple's request header: stray terminal bytes (escape sequences, control
    /// chars, padding) are stripped, and anything that isn't 6 digits (too
    /// short/long, no digits) is rejected so the caller re-prompts. This keeps
    /// the vendored `HeaderValue::from_str(&code).unwrap()` from ever seeing
    /// input that would panic it.
    #[test]
    fn sanitize_2fa_code_keeps_only_six_digits() {
        // Clean code.
        assert_eq!(sanitize_2fa_code("458495"), Some("458495".to_string()));
        // Trailing newline + padding whitespace (the usual read_line shapes).
        assert_eq!(sanitize_2fa_code("  458495\r\n"), Some("458495".to_string()));
        // Stray terminal bytes around the digits are stripped, not fatal.
        assert_eq!(
            sanitize_2fa_code("\u{1b}[?25h458495\u{7}"),
            Some("458495".to_string())
        );
        // Digits separated by spaces still count.
        assert_eq!(sanitize_2fa_code("458 495"), Some("458495".to_string()));
        // Too short / too long / no digits -> re-prompt.
        assert_eq!(sanitize_2fa_code("45849"), None);
        assert_eq!(sanitize_2fa_code("4584955"), None);
        assert_eq!(sanitize_2fa_code(""), None);
        assert_eq!(sanitize_2fa_code("abcdef"), None);
    }

    /// The quoted reply's tg fields follow Apple's wire format
    /// `r:<part>:<start>:<length>:<UUID>` — rustpush builds the key as
    /// `r:{reply_part}:{reply_guid}`, so the start/length/uuid triple rides
    /// inside reply_guid. Length counts UTF-16 code units (emoji = 2), not
    /// chars or bytes.
    #[test]
    fn quoted_reply_uses_the_apple_tg_format() {
        let (part, guid) = quoted_reply_fields("hey bot", "GUID-123");
        assert_eq!(part, "0");
        assert_eq!(
            format!("r:{part}:{guid}"),
            "r:0:0:7:GUID-123",
            "tg must be r:<part>:<start>:<length>:<UUID>"
        );
        // UTF-16 code units, not chars (6) or bytes (8): héllo = 5 + 🎉 = 2.
        let (part, guid) = quoted_reply_fields("héllo🎉", "G");
        assert_eq!(format!("r:{part}:{guid}"), "r:0:0:7:G");
        // Empty target text -> zero length, still well-formed.
        let (part, guid) = quoted_reply_fields("", "G");
        assert_eq!(format!("r:{part}:{guid}"), "r:0:0:0:G");
    }

    /// The conversation-context window: only messages within the lookback
    /// window are attached, the count is capped (newest kept), and a
    /// redelivered guid is not recorded twice.
    #[test]
    fn history_window_filters_by_age_and_caps_count() {
        let mut history = HashMap::new();
        let now = 1_000_000_000_000u64; // fixed "now" in ms
        let msg = |guid: &str, text: &str, age_s: u64| InboundMessage {
            chat_id: 1,
            chat_name: None,
            chat_identifier: None,
            is_group: false,
            sender: Some("alice@example.com".into()),
            text: Some(text.into()),
            participants: None,
            guid: Some(guid.into()),
            is_from_me: false,
            reply_guid: None,
            timestamp: Some(now - age_s * 1000),
            attachments: Vec::new(),
            reaction: None,
            event: None,
            is_owner: false,
            owner_addresses: vec![],
            history: vec![],
        };

        // An hour-old message is outside a 30-minute window...
        let win = push_history(&mut history, &msg("OLD", "old", 3600), now, 1800, 50);
        assert!(win.is_empty(), "old message must not be in the window: {win:?}");
        // ...but a fresh one is.
        let win = push_history(&mut history, &msg("NEW", "fresh", 5), now, 1800, 50);
        assert_eq!(win.len(), 1);
        assert_eq!(win[0].guid, "NEW");
        // Both accumulate, oldest first.
        let win = push_history(&mut history, &msg("NEW2", "newer", 1), now, 1800, 50);
        assert_eq!(win.iter().map(|h| h.guid.as_str()).collect::<Vec<_>>(), vec!["NEW", "NEW2"]);
        // A redelivered guid (same guid, later push) is not recorded twice.
        let win = push_history(&mut history, &msg("NEW2", "newer", 1), now, 1800, 50);
        assert_eq!(win.len(), 2, "duplicate guid must not duplicate history");
        // The cap keeps the newest `max` messages.
        let mut capped = HashMap::new();
        for i in 0..10 {
            push_history(
                &mut capped,
                &msg(&format!("G{i}"), "x", 0),
                now,
                0, // no age filtering
                3,
            );
        }
        let win = push_history(&mut capped, &msg("G9", "x", 0), now, 0, 3);
        assert_eq!(
            win.iter().map(|h| h.guid.as_str()).collect::<Vec<_>>(),
            vec!["G7", "G8", "G9"],
            "cap must keep the newest messages"
        );
    }

    /// The context window persists across restarts: save → load round-trips
    /// (the bot's memory is the window, so it must survive the daemon), and a
    /// corrupt or missing file starts fresh instead of failing.
    #[test]
    fn history_persists_across_restarts() {
        let dir = std::env::temp_dir().join(format!("cider-history-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.json");

        let mut hist: HashMap<i64, VecDeque<HistoryMessage>> = HashMap::new();
        hist.insert(
            7,
            VecDeque::from([HistoryMessage {
                sender: Some("alice@x.com".into()),
                text: Some("remember this".into()),
                guid: "H-1".into(),
                timestamp: Some(now_ms()),
                is_from_me: false,
                attachments: vec![],
                reaction: None,
                event: None,
            }]),
        );
        save_history(&path, &hist);
        assert!(path.exists(), "history.json was not written");

        // "Restart": load from disk — the window and its chat id survive.
        let loaded = load_history(&path);
        assert_eq!(loaded.len(), 1);
        let entries = &loaded[&7];
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].guid, "H-1");
        assert_eq!(entries[0].text.as_deref(), Some("remember this"));
        assert!(entries[0].timestamp.is_some());

        // A corrupt file starts fresh rather than failing.
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(load_history(&path).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tapback reactions map to the agent's reaction vocabulary; the reacted-
    /// to message's guid/text ride along so the agent can target or quote it.
    #[test]
    fn reaction_info_maps_tapbacks_to_agent_vocabulary() {
        let rm = |reaction: Reaction, enable: bool| ReactMessage {
            to_uuid: "TARGET-GUID".into(),
            to_part: None,
            reaction: ReactMessageType::React { reaction, enable },
            to_text: "the message".into(),
            embedded_profile: None,
        };
        // The six canonical tapbacks keep their agent names.
        for (reaction, name) in [
            (Reaction::Heart, "love"),
            (Reaction::Like, "like"),
            (Reaction::Dislike, "dislike"),
            (Reaction::Laugh, "laugh"),
            (Reaction::Emphasize, "emphasize"),
            (Reaction::Question, "question"),
        ] {
            let info = reaction_info(&rm(reaction, true));
            assert_eq!(info.reaction, name);
            assert!(info.added);
            assert_eq!(info.target_guid, "TARGET-GUID");
            assert_eq!(info.target_text.as_deref(), Some("the message"));
        }
        // Emoji tapbacks pass the emoji through.
        let info = reaction_info(&rm(Reaction::Emoji("🔥".into()), true));
        assert_eq!(info.reaction, "🔥");
        // An un-tapback is still an event the agent may want to know about.
        let info = reaction_info(&rm(Reaction::Heart, false));
        assert!(!info.added, "enable=false means the reaction was removed");
    }

    /// Images and audio get their bytes inlined (base64) for the agent; video
    /// and other files stay metadata-only so big attachments can't bloat the
    /// webhook payload.
    #[test]
    fn attachment_data_rule_covers_images_and_audio_only() {
        assert!(attachment_wants_data("image/jpeg"));
        assert!(attachment_wants_data("image/heif"));
        assert!(attachment_wants_data("audio/mp4"));
        assert!(attachment_wants_data("audio/mpeg"));
        assert!(!attachment_wants_data("video/quicktime"));
        assert!(!attachment_wants_data("application/pdf"));
        assert!(!attachment_wants_data(""));
    }
}