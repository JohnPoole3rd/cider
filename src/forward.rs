//! Ordered message dispatch with agent actions: the bridge's "receive -> ask
//! the agent -> act" pipeline, with one ordering guarantee that matters for a
//! busy group chat: **a burst of messages is answered in the order it arrived.**
//!
//! The naive design (`tokio::spawn` per message) lets every message's webhook
//! call run concurrently, so actions go out in whatever order the agent happens
//! to finish them. [`Forwarder`] instead keeps a per-chat queue: a chat's
//! messages are processed strictly one at a time (the agent's [`AgentAction`]
//! awaited + performed before the next is taken), while *different* chats run
//! in parallel and never block each other.
//!
//! While a chat's worker waits on the agent it keeps that chat's typing
//! indicator lit (re-emitting periodically, so a long generation doesn't leave
//! the dots expired), then performs whichever action the agent chose: a plain
//! send, a quoted reply, a tapback reaction, a member change, sharing the
//! contact card, or silence.
//!
//! The agent and the reply sink are traits so the ordering + action logic can
//! be unit tested with mocks (varying "typing" latency) without a live Apple
//! session.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::agent::{AgentAction, AgentClient};
use crate::engagement::EngagementGate;
use crate::transport::{ImessageTransport, InboundMessage, Mention};

/// Re-emit the typing indicator this often while waiting on the agent, so a
/// long (e.g. reasoning) generation doesn't leave the indicator expired
/// mid-wait. Apple clears typing on its own after a few seconds.
const TYPING_REEMIT: Duration = Duration::from_secs(10);

/// The agent side of dispatch: hand it the inbound message, get back the
/// [`AgentAction`] to perform (`None` = the agent chose not to reply / the
/// webhook failed).
#[async_trait]
pub trait Agent: Send + Sync {
    async fn action(&self, m: &InboundMessage) -> Option<AgentAction>;
}

/// The transport side of dispatch: perform the agent's chosen action over
/// iMessage and record that the bot talked.
#[async_trait]
pub trait ReplySink: Send + Sync {
    /// Send a plain text message to the chat, with optional @mentions
    /// (each mention's `text` is highlighted in `text` as a tappable
    /// mention); returns the sent message's guid.
    async fn send_reply(
        &self,
        chat_id: i64,
        text: String,
        mentions: &[Mention],
    ) -> Result<String>;
    /// Record that the bot acted in this chat (sent, edited, or unsent a
    /// message). Keeps the engagement gate's conversation window open and
    /// enables inline-reply-to-bot detection on the next inbound message.
    fn note_bot_send(&self, chat_id: i64, guid: &str, when: Instant);
    /// Send a quoted / inline reply to `target_guid`, with optional
    /// @mentions. `target_text` is the quoted message's text — its length
    /// goes into the quote's wire format so Apple's clients render the quote
    /// preview.
    async fn send_quoted_reply(
        &self,
        chat_id: i64,
        text: String,
        mentions: &[Mention],
        target_guid: &str,
        target_text: &str,
    ) -> Result<String>;
    /// Tapback-react to `target_guid` with `reaction` (one of the canonical
    /// six, or an emoji). `target_text` is the reacted-to message's text, for
    /// the "Loved …" notification other clients render.
    async fn react(
        &self,
        chat_id: i64,
        target_guid: &str,
        reaction: &str,
        target_text: &str,
    ) -> Result<()>;
    /// Edit a message in place: replace `target_guid`'s content with new
    /// text (and optional @mentions). The message keeps its guid.
    async fn edit_message(
        &self,
        chat_id: i64,
        target_guid: &str,
        text: String,
        mentions: &[Mention],
    ) -> Result<()>;
    /// Unsend (remove) `target_guid` from the chat.
    async fn unsend_message(&self, chat_id: i64, target_guid: &str) -> Result<()>;
    /// Add and/or remove people in the chat. Each entry is an address (email
    /// or phone number); the transport normalizes them to the chat's
    /// participant form and sends the participant change.
    async fn manage_members(&self, chat_id: i64, add: &[String], remove: &[String]) -> Result<()>;
    /// Share the bot's contact card (vCard) in the chat — the card is built
    /// by the bridge from its config + the bot's own address; with the card
    /// switched off this falls back to a plain message carrying the address.
    async fn send_vcard(&self, chat_id: i64) -> Result<String>;
    /// Light the typing indicator for `chat_id` ("started typing").
    async fn start_typing(&self, chat_id: i64) -> Result<()>;
    /// Clear the typing indicator for `chat_id` ("stopped typing").
    async fn stop_typing(&self, chat_id: i64) -> Result<()>;
}

/// Dispatches already-gated inbound messages to the agent and performs the
/// returned actions.
///
/// Each chat gets its own worker task fed by an unbounded queue, so that chat's
/// messages are handled strictly in arrival order while other chats proceed in
/// parallel. The worker is spawned lazily on a chat's first message and lives
/// for the daemon's lifetime (one lightweight task per active chat).
pub struct Forwarder<A, S> {
    agent: Arc<A>,
    sink: Arc<S>,
    /// One queue per chat, keyed by `chat_id`. The sender is held here so the
    /// chat's worker stays alive; dropping the Forwarder closes every queue and
    /// lets the workers drain + exit.
    chats: HashMap<i64, mpsc::UnboundedSender<InboundMessage>>,
}

impl<A: Agent + 'static, S: ReplySink + 'static> Forwarder<A, S> {
    pub fn new(agent: Arc<A>, sink: Arc<S>) -> Self {
        Self {
            agent,
            sink,
            chats: HashMap::new(),
        }
    }

    /// Queue one (already-gated, already-enriched) message for dispatch. The
    /// first message for a chat spawns that chat's worker; every message is then
    /// handled in arrival order — the worker lights the typing indicator, awaits
    /// the agent's action, performs it, then takes the next, so a burst is
    /// answered in the order it came in even while the agent is still "typing".
    pub fn dispatch(&mut self, m: InboundMessage) {
        let chat_id = m.chat_id;
        if !self.chats.contains_key(&chat_id) {
            let (tx, mut rx) = mpsc::unbounded_channel::<InboundMessage>();
            let agent = self.agent.clone();
            let sink = self.sink.clone();
            tokio::spawn(async move {
                while let Some(m) = rx.recv().await {
                    let chat = m
                        .chat_name
                        .clone()
                        .unwrap_or_else(|| format!("chat {}", m.chat_id));
                    log::info!(
                        "inbound [{}] {}: {}",
                        chat,
                        m.sender.as_deref().unwrap_or("?"),
                        inbound_summary(&m)
                    );

                    // Typing indicator on while we wait on the agent, then
                    // perform whichever action(s) the agent chose — several
                    // in one turn run in order (e.g. react AND reply).
                    let action = with_typing(&*sink, m.chat_id, agent.action(&m)).await;

                    for action in flatten_actions(action) {
                        match action {
                            AgentAction::Send { text, mentions } => {
                                match sink.send_reply(m.chat_id, text, &mentions).await {
                                    Ok(guid) => {
                                        log::info!("replied to {}", chat);
                                        sink.note_bot_send(m.chat_id, &guid, Instant::now());
                                    }
                                    Err(e) => log::error!("send failed: {e:#}"),
                                }
                            }
                            AgentAction::Reply {
                                text,
                                mentions,
                                target_guid,
                            } => {
                                // Default the quote target to the triggering
                                // message; an explicit target is looked up in
                                // the message's recent-context history so the
                                // quote carries the right target text.
                                let (target, target_text) =
                                    resolve_target(&m, target_guid);
                                match sink
                                    .send_quoted_reply(m.chat_id, text, &mentions, &target, &target_text)
                                    .await
                                {
                                    Ok(guid) => {
                                        log::info!("quoted reply to {}", chat);
                                        sink.note_bot_send(m.chat_id, &guid, Instant::now());
                                    }
                                    Err(e) => log::error!("quoted reply failed: {e:#}"),
                                }
                            }
                            AgentAction::React {
                                reaction,
                                target_guid,
                            } => {
                                // Default the reaction target to the triggering
                                // message; a reaction isn't a "message", so it
                                // does not open the conversation window.
                                let (target, target_text) =
                                    resolve_target(&m, target_guid);
                                if let Err(e) =
                                    sink.react(m.chat_id, &target, &reaction, &target_text).await
                                {
                                    log::error!("reaction failed: {e:#}");
                                }
                            }
                            AgentAction::Edit {
                                text,
                                mentions,
                                target_guid,
                            } => {
                                // Default the edit target to the triggering
                                // message (e.g. an edit event's target); an
                                // explicit target is looked up in history. The
                                // edited message keeps its guid, so the gate
                                // keeps tracking it for reply detection.
                                let (target, _) = resolve_target(&m, target_guid);
                                match sink
                                    .edit_message(m.chat_id, &target, text, &mentions)
                                    .await
                                {
                                    Ok(()) => {
                                        log::info!("edited a message in {}", chat);
                                        sink.note_bot_send(m.chat_id, &target, Instant::now());
                                    }
                                    Err(e) => log::error!("edit failed: {e:#}"),
                                }
                            }
                            AgentAction::Unsend { target_guid } => {
                                // Default the unsend target to the triggering
                                // message (e.g. an unsend event's target); an
                                // explicit target is looked up in history.
                                let (target, _) = resolve_target(&m, target_guid);
                                match sink.unsend_message(m.chat_id, &target).await {
                                    Ok(()) => {
                                        log::info!("unsent a message in {}", chat);
                                        sink.note_bot_send(m.chat_id, &target, Instant::now());
                                    }
                                    Err(e) => log::error!("unsend failed: {e:#}"),
                                }
                            }
                            AgentAction::Members { add, remove } => {
                                // Member changes aren't messages (no guid to
                                // track), so they don't open the conversation
                                // window.
                                match sink.manage_members(m.chat_id, &add, &remove).await {
                                    Ok(()) => {
                                        log::info!("member change applied in {}", chat);
                                    }
                                    Err(e) => log::error!("member change failed: {e:#}"),
                                }
                            }
                            AgentAction::VCard => {
                                match sink.send_vcard(m.chat_id).await {
                                    Ok(guid) => {
                                        log::info!("shared contact card in {}", chat);
                                        sink.note_bot_send(m.chat_id, &guid, Instant::now());
                                    }
                                    Err(e) => log::error!("vcard failed: {e:#}"),
                                }
                            }
                            // The agent chose silence (or didn't reply).
                            // Receipts still went out from the pump.
                            AgentAction::None => {
                                log::debug!("agent silent in [{}]", chat);
                            }
                            // flatten_actions already removed nested Multis.
                            AgentAction::Multi(actions) => {
                                log::debug!(
                                    "nested multi-action ({} actions) in [{}]",
                                    actions.len(),
                                    chat
                                );
                            }
                        }
                    }

                    // Clear the typing indicator once the action has been
                    // performed (or deliberately skipped).
                    let _ = sink.stop_typing(m.chat_id).await;
                }
            });
            self.chats.insert(chat_id, tx);
        }
        if let Some(tx) = self.chats.get(&chat_id) {
            // Unbounded send: never blocks, never fails. A chat's queue only
            // grows if the agent is slower than the senders, which for a
            // ~20-person group is a handful of messages at most.
            let _ = tx.send(m);
        }
    }
}

/// Run the agent call while keeping the chat's typing indicator lit: start it
/// and re-emit every [`TYPING_REEMIT`] so a long generation doesn't leave the
/// dots expired. The caller owns stopping the indicator once the action has
/// been performed, so the dots stay lit until the reply is actually out.
async fn with_typing<S: ReplySink + ?Sized>(
    sink: &S,
    chat_id: i64,
    fut: impl std::future::Future<Output = Option<AgentAction>>,
) -> Option<AgentAction> {
    let _ = sink.start_typing(chat_id).await;
    let mut tick = tokio::time::interval(TYPING_REEMIT);
    tick.tick().await; // the first tick is immediate; skip it
    tokio::pin!(fut);
    loop {
        tokio::select! {
            _ = tick.tick() => { let _ = sink.start_typing(chat_id).await; }
            a = &mut fut => break a,
        }
    }
}

// ------------------------------------------------------------------ real impls

/// Flatten the agent's chosen action(s) into the ordered list to perform:
/// `None` (no reply) → empty, a single action → one element, a `Multi` → its
/// items (nested `Multi`s flattened recursively, defensively).
fn flatten_actions(action: Option<AgentAction>) -> Vec<AgentAction> {
    match action {
        None => Vec::new(),
        Some(AgentAction::Multi(actions)) => actions
            .into_iter()
            .flat_map(|a| match a {
                AgentAction::Multi(inner) => flatten_actions(Some(AgentAction::Multi(inner))),
                other => vec![other],
            })
            .collect(),
        Some(a) => vec![a],
    }
}

/// A one-line description of an inbound message for the log: its text, or
/// what it reacted, or what it attached — so reaction-only and
/// attachment-only messages don't log as blank.
fn inbound_summary(m: &InboundMessage) -> String {
    if let Some(r) = &m.reaction {
        let verb = if r.added { "reacted" } else { "removed reaction" };
        match r.target_text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            Some(t) => format!("{verb} {} to \"{t}\"", r.reaction),
            None => format!("{verb} {} to a message", r.reaction),
        }
    } else if let Some(ev) = &m.event {
        match ev.kind.as_str() {
            "edit" => format!(
                "edited a message to \"{}\"",
                m.text.as_deref().unwrap_or("").trim()
            ),
            "members" => "changed the member list".to_string(),
            "rename" => "renamed the group".to_string(),
            _ => "unsent a message".to_string(),
        }
    } else if let Some(t) = m.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        t.chars().take(80).collect()
    } else if !m.attachments.is_empty() {
        let names: Vec<&str> = m.attachments.iter().filter_map(|a| a.name.as_deref()).collect();
        if names.is_empty() {
            format!("{} attachment(s)", m.attachments.len())
        } else {
            format!("attachment(s): {}", names.join(", "))
        }
    } else {
        "(no content)".to_string()
    }
}

/// Resolve a react/reply/edit/unsend target: no `target_guid` (or a guid
/// matching the default target) targets the triggering message — or, when the
/// trigger is a tapback reaction / message event, the message it reacted to /
/// edited / unsent (acting on the reaction or event envelope itself is rarely
/// what the agent wants). Any other guid is looked up in the message's
/// recent-context history, so the action carries the *target's* text (for the
/// quote preview / tapback summary). A guid that matches no history entry
/// still targets that guid, falling back to the triggering message's text.
fn resolve_target(m: &InboundMessage, target_guid: Option<String>) -> (String, String) {
    let default_target = m
        .reaction
        .as_ref()
        .map(|r| r.target_guid.clone())
        .or_else(|| m.event.as_ref().map(|e| e.target_guid.clone()))
        .or_else(|| m.guid.clone())
        .unwrap_or_default();
    let fallback_text = m
        .reaction
        .as_ref()
        .and_then(|r| r.target_text.clone())
        .or_else(|| m.text.clone())
        .unwrap_or_default();
    match target_guid.filter(|g| !g.trim().is_empty()) {
        Some(g) if !g.eq_ignore_ascii_case(&default_target) => {
            let text = m
                .history
                .iter()
                .find(|h| h.guid.eq_ignore_ascii_case(&g))
                .and_then(|h| h.text.clone())
                .unwrap_or_else(|| fallback_text.clone());
            (g, text)
        }
        _ => (default_target, fallback_text),
    }
}

/// The production [`Agent`]: the webhook client, unchanged.
#[async_trait]
impl Agent for AgentClient {
    async fn action(&self, m: &InboundMessage) -> Option<AgentAction> {
        AgentClient::action(self, m).await
    }
}

/// The production [`ReplySink`]: performs each action over iMessage via the
/// transport and keeps the engagement gate's conversation window open.
pub struct TransportSink {
    transport: Arc<ImessageTransport>,
    gate: Arc<std::sync::Mutex<EngagementGate>>,
}

impl TransportSink {
    pub fn new(transport: Arc<ImessageTransport>, gate: Arc<std::sync::Mutex<EngagementGate>>) -> Self {
        Self { transport, gate }
    }
}

#[async_trait]
impl ReplySink for TransportSink {
    async fn send_reply(
        &self,
        chat_id: i64,
        text: String,
        mentions: &[Mention],
    ) -> Result<String> {
        self.transport.send_reply(chat_id, text, mentions).await
    }

    fn note_bot_send(&self, chat_id: i64, guid: &str, when: Instant) {
        self.gate.lock().unwrap().note_bot_send(chat_id, guid, when);
    }

    async fn send_quoted_reply(
        &self,
        chat_id: i64,
        text: String,
        mentions: &[Mention],
        target_guid: &str,
        target_text: &str,
    ) -> Result<String> {
        self.transport
            .send_quoted_reply(chat_id, text, mentions, target_guid, target_text)
            .await
    }

    async fn react(
        &self,
        chat_id: i64,
        target_guid: &str,
        reaction: &str,
        target_text: &str,
    ) -> Result<()> {
        self.transport
            .send_reaction(chat_id, target_guid, reaction, target_text)
            .await
    }

    async fn edit_message(
        &self,
        chat_id: i64,
        target_guid: &str,
        text: String,
        mentions: &[Mention],
    ) -> Result<()> {
        self.transport
            .edit_message(chat_id, target_guid, text, mentions)
            .await
    }

    async fn unsend_message(&self, chat_id: i64, target_guid: &str) -> Result<()> {
        self.transport.unsend_message(chat_id, target_guid).await
    }

    async fn manage_members(&self, chat_id: i64, add: &[String], remove: &[String]) -> Result<()> {
        self.transport.manage_members(chat_id, add, remove).await
    }

    async fn send_vcard(&self, chat_id: i64) -> Result<String> {
        self.transport.send_vcard(chat_id).await
    }

    async fn start_typing(&self, chat_id: i64) -> Result<()> {
        self.transport.send_typing(chat_id, true).await
    }

    async fn stop_typing(&self, chat_id: i64) -> Result<()> {
        self.transport.send_typing(chat_id, false).await
    }
}

// ---------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Mock agent that replies to everything with a plain send, but with
    /// *decreasing* latency as messages arrive. An unordered dispatch would
    /// send the later (faster) replies first — i.e. out of order — so this mock
    /// makes the ordering guarantee actually testable rather than accidentally
    /// true.
    struct SlowThenFastAgent;

    #[async_trait]
    impl Agent for SlowThenFastAgent {
        async fn action(&self, m: &InboundMessage) -> Option<AgentAction> {
            let text = m.text.clone().unwrap_or_default();
            let delay_ms = match text.as_str() {
                "one" => 200,
                "two" => 150,
                "three" => 100,
                _ => 50,
            };
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            Some(AgentAction::Send {
                text: format!("re: {text}"),
                mentions: vec![],
            })
        }
    }

    /// Mock agent that returns a different action per message, so each dispatch
    /// path (send / none / react / reply / edit / unsend / members / vcard /
    /// multi) can be asserted.
    struct ActionAgent;

    #[async_trait]
    impl Agent for ActionAgent {
        async fn action(&self, m: &InboundMessage) -> Option<AgentAction> {
            Some(match m.text.as_deref().unwrap_or("") {
                "send me" => AgentAction::Send {
                    text: "hello".into(),
                    mentions: vec![],
                },
                "silence" => AgentAction::None,
                "react" => AgentAction::React {
                    reaction: "love".into(),
                    target_guid: None,
                },
                "quote" => AgentAction::Reply {
                    text: "quoted".into(),
                    mentions: vec![],
                    target_guid: None,
                },
                "edit" => AgentAction::Edit {
                    text: "corrected".into(),
                    mentions: vec![],
                    target_guid: None,
                },
                "unsend" => AgentAction::Unsend { target_guid: None },
                "mention" => AgentAction::Send {
                    text: "hey @john, you around?".into(),
                    mentions: vec![Mention {
                        text: "@john".into(),
                        address: "john@example.com".into(),
                    }],
                },
                "members" => AgentAction::Members {
                    add: vec!["alice@example.com".into()],
                    remove: vec!["bob@example.com".into()],
                },
                "vcard" => AgentAction::VCard,
                "multi" => AgentAction::Multi(vec![
                    AgentAction::React {
                        reaction: "like".into(),
                        target_guid: None,
                    },
                    AgentAction::Send {
                        text: "and a message".into(),
                        mentions: vec![],
                    },
                    AgentAction::Members {
                        add: vec!["carol@example.com".into()],
                        remove: vec![],
                    },
                ]),
                _ => AgentAction::Send {
                    text: m.text.clone().unwrap_or_default(),
                    mentions: vec![],
                },
            })
        }
    }

    /// Every sink call, recorded in order, so tests can assert the exact
    /// dispatch sequence deterministically (no sleeps).
    #[derive(Debug, Clone, PartialEq)]
    enum SinkEvent {
        Send(i64, String, Vec<Mention>),
        QuotedReply(i64, String, Vec<Mention>, String, String),
        React(i64, String, String, String),
        Edit(i64, String, String, Vec<Mention>),
        Unsend(i64, String),
        Members(i64, Vec<String>, Vec<String>),
        VCard(i64),
        TypingStart(i64),
        TypingStop(i64),
    }

    struct RecordingSink {
        tx: mpsc::UnboundedSender<SinkEvent>,
    }

    #[async_trait]
    impl ReplySink for RecordingSink {
        async fn send_reply(
            &self,
            chat_id: i64,
            text: String,
            mentions: &[Mention],
        ) -> Result<String> {
            let guid = format!("guid-send-{}-{}", chat_id, text.len());
            let _ = self
                .tx
                .send(SinkEvent::Send(chat_id, text, mentions.to_vec()));
            Ok(guid)
        }

        fn note_bot_send(&self, _chat_id: i64, _guid: &str, _when: Instant) {}

        async fn send_quoted_reply(
            &self,
            chat_id: i64,
            text: String,
            mentions: &[Mention],
            target_guid: &str,
            target_text: &str,
        ) -> Result<String> {
            let guid = format!("guid-quoted-{}-{}", chat_id, text.len());
            let _ = self.tx.send(SinkEvent::QuotedReply(
                chat_id,
                text,
                mentions.to_vec(),
                target_guid.to_string(),
                target_text.to_string(),
            ));
            Ok(guid)
        }

        async fn react(
            &self,
            chat_id: i64,
            target_guid: &str,
            reaction: &str,
            target_text: &str,
        ) -> Result<()> {
            let _ = self.tx.send(SinkEvent::React(
                chat_id,
                reaction.to_string(),
                target_guid.to_string(),
                target_text.to_string(),
            ));
            Ok(())
        }

        async fn edit_message(
            &self,
            chat_id: i64,
            target_guid: &str,
            text: String,
            mentions: &[Mention],
        ) -> Result<()> {
            let _ = self.tx.send(SinkEvent::Edit(
                chat_id,
                target_guid.to_string(),
                text,
                mentions.to_vec(),
            ));
            Ok(())
        }

        async fn unsend_message(&self, chat_id: i64, target_guid: &str) -> Result<()> {
            let _ = self
                .tx
                .send(SinkEvent::Unsend(chat_id, target_guid.to_string()));
            Ok(())
        }

        async fn manage_members(&self, chat_id: i64, add: &[String], remove: &[String]) -> Result<()> {
            let _ = self
                .tx
                .send(SinkEvent::Members(chat_id, add.to_vec(), remove.to_vec()));
            Ok(())
        }

        async fn send_vcard(&self, chat_id: i64) -> Result<String> {
            let _ = self.tx.send(SinkEvent::VCard(chat_id));
            Ok(format!("guid-vcard-{}", chat_id))
        }

        async fn start_typing(&self, chat_id: i64) -> Result<()> {
            let _ = self.tx.send(SinkEvent::TypingStart(chat_id));
            Ok(())
        }

        async fn stop_typing(&self, chat_id: i64) -> Result<()> {
            let _ = self.tx.send(SinkEvent::TypingStop(chat_id));
            Ok(())
        }
    }

    fn msg(chat_id: i64, text: &str) -> InboundMessage {
        InboundMessage {
            chat_id,
            chat_name: Some("Test Chat".into()),
            chat_identifier: None,
            is_group: true,
            sender: Some("alice@example.com".into()),
            text: Some(text.into()),
            participants: None,
            guid: Some(format!("guid-{chat_id}-{text}")),
            is_from_me: false,
            reply_guid: None,
            timestamp: None,
            attachments: Vec::new(),
            reaction: None,
            event: None,
            is_owner: false,
            owner_addresses: vec![],
            bot_handle: None,
            history: vec![],
        }
    }

    /// Drain the sink channel, collecting events until `want` non-typing events
    /// arrive (typing start/stop are filtered out unless `count_typing`).
    async fn drain(rx: &mut mpsc::UnboundedReceiver<SinkEvent>, want: usize) -> Vec<SinkEvent> {
        let mut got = Vec::new();
        while got.len() < want {
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("timed out waiting for events")
                .expect("sink channel closed early");
            match ev {
                SinkEvent::TypingStart(_) | SinkEvent::TypingStop(_) => {}
                other => got.push(other),
            }
        }
        got
    }

    /// The core guarantee: a burst of messages to one chat is answered in
    /// arrival order, even though the agent's "typing" time varies per message.
    #[tokio::test]
    async fn replies_are_sent_in_arrival_order_within_a_chat() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fwd = Forwarder::new(
            Arc::new(SlowThenFastAgent),
            Arc::new(RecordingSink { tx }),
        );

        // Four messages to the same chat, back-to-back. Lat decreasing:
        // one=200ms, two=150ms, three=100ms, four=50ms.
        for text in ["one", "two", "three", "four"] {
            fwd.dispatch(msg(42, text));
        }

        let got = drain(&mut rx, 4).await;
        let texts: Vec<String> = got
            .iter()
            .map(|e| match e {
                SinkEvent::Send(_, t, _) => t.clone(),
                _ => panic!("expected sends, got {e:?}"),
            })
            .collect();
        assert_eq!(
            texts,
            vec!["re: one", "re: two", "re: three", "re: four"],
            "replies must be sent in arrival order, not in whatever order the agent finishes typing"
        );
        assert!(
            got.iter()
                .all(|e| matches!(e, SinkEvent::Send(42, _, _) )),
            "every reply must route back to the originating chat"
        );
    }

    /// Different chats are independent: each keeps its own arrival order, and
    /// they interleave freely without blocking one another.
    #[tokio::test]
    async fn messages_to_different_chats_are_answered_independently() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fwd = Forwarder::new(
            Arc::new(SlowThenFastAgent),
            Arc::new(RecordingSink { tx }),
        );

        // Two chats, interleaved on arrival.
        fwd.dispatch(msg(1, "a1"));
        fwd.dispatch(msg(2, "b1"));
        fwd.dispatch(msg(1, "a2"));
        fwd.dispatch(msg(2, "b2"));

        let got = drain(&mut rx, 4).await;

        // Within each chat, arrival order is preserved; across chats, order is
        // unconstrained (they run in parallel).
        let chat1: Vec<String> = got
            .iter()
            .filter_map(|e| match e {
                SinkEvent::Send(1, t, _) => Some(t.clone()),
                _ => None,
            })
            .collect();
        let chat2: Vec<String> = got
            .iter()
            .filter_map(|e| match e {
                SinkEvent::Send(2, t, _) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(chat1, vec!["re: a1", "re: a2"], "chat 1 keeps its arrival order");
        assert_eq!(chat2, vec!["re: b1", "re: b2"], "chat 2 keeps its arrival order");
    }

    /// Each action type is dispatched to the right sink method: send / none
    /// (silent) / react / quoted reply / edit / unsend / members / vcard /
    /// mention.
    #[tokio::test]
    async fn each_action_type_is_dispatched_to_the_right_sink_method() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fwd = Forwarder::new(Arc::new(ActionAgent), Arc::new(RecordingSink { tx }));

        for text in [
            "send me",
            "silence",
            "react",
            "quote",
            "edit",
            "unsend",
            "members",
            "vcard",
            "mention",
        ] {
            fwd.dispatch(msg(7, text));
        }

        // "silence" produces no sink event, so the other eight arrive.
        let got = drain(&mut rx, 8).await;
        assert_eq!(
            got,
            vec![
                SinkEvent::Send(7, "hello".into(), vec![]),
                SinkEvent::React(7, "love".into(), "guid-7-react".into(), "react".into()),
                SinkEvent::QuotedReply(7, "quoted".into(), vec![], "guid-7-quote".into(), "quote".into()),
                SinkEvent::Edit(7, "guid-7-edit".into(), "corrected".into(), vec![]),
                SinkEvent::Unsend(7, "guid-7-unsend".into()),
                SinkEvent::Members(
                    7,
                    vec!["alice@example.com".into()],
                    vec!["bob@example.com".into()]
                ),
                SinkEvent::VCard(7),
                SinkEvent::Send(
                    7,
                    "hey @john, you around?".into(),
                    vec![Mention {
                        text: "@john".into(),
                        address: "john@example.com".into(),
                    }],
                ),
            ],
            "each action must map to its sink method, targeting the triggering message"
        );
    }

    /// A Multi action performs every sub-action, in order, in one turn (the
    /// typing indicator still brackets the whole thing): react + send + members.
    #[tokio::test]
    async fn multi_action_performs_every_sub_action_in_order() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fwd = Forwarder::new(Arc::new(ActionAgent), Arc::new(RecordingSink { tx }));

        fwd.dispatch(msg(8, "multi"));

        let got = drain(&mut rx, 3).await;
        assert_eq!(
            got,
            vec![
                SinkEvent::React(8, "like".into(), "guid-8-multi".into(), "multi".into()),
                SinkEvent::Send(8, "and a message".into(), vec![]),
                SinkEvent::Members(8, vec!["carol@example.com".into()], vec![]),
            ],
            "a Multi action must perform each sub-action in order, defaulting targets to the triggering message"
        );
    }

    /// A react/reply that names a *different* message (via target_guid, from
    /// the conversation context) targets that message and carries its text —
    /// while an unknown guid still targets itself, falling back to the
    /// triggering message's text.
    #[test]
    fn resolve_target_picks_the_named_message_and_its_text() {
        let mut m = msg(9, "triggering message");
        m.history = vec![
            crate::transport::HistoryMessage {
                sender: Some("alice@example.com".into()),
                text: Some("earlier message".into()),
                guid: "HIST-1".into(),
                timestamp: None,
                is_from_me: false,
                attachments: vec![],
                reaction: None,
                event: None,
            },
            crate::transport::HistoryMessage {
                sender: None,
                text: None,
                guid: "HIST-2".into(),
                timestamp: None,
                is_from_me: true,
                attachments: vec![],
                reaction: None,
                event: None,
            },
        ];

        // No target -> the triggering message and its text.
        assert_eq!(
            resolve_target(&m, None),
            ("guid-9-triggering message".into(), "triggering message".into())
        );
        // The triggering message's own guid -> same.
        assert_eq!(
            resolve_target(&m, Some("guid-9-triggering message".into())),
            ("guid-9-triggering message".into(), "triggering message".into())
        );
        // A history guid -> that message and its text.
        assert_eq!(
            resolve_target(&m, Some("HIST-1".into())),
            ("HIST-1".into(), "earlier message".into())
        );
        // A history entry with no text -> falls back to the triggering text.
        assert_eq!(
            resolve_target(&m, Some("HIST-2".into())),
            ("HIST-2".into(), "triggering message".into())
        );
        // An unknown guid -> targets it, with the triggering text as fallback.
        assert_eq!(
            resolve_target(&m, Some("MADE-UP".into())),
            ("MADE-UP".into(), "triggering message".into())
        );
        // An empty/whitespace target -> the triggering message.
        assert_eq!(
            resolve_target(&m, Some("  ".into())),
            ("guid-9-triggering message".into(), "triggering message".into())
        );
    }

    /// A reaction trigger's default target is the message it reacted to (not
    /// the reaction event itself), carrying the reacted-to message's text —
    /// so "reply" / "react back" without an explicit target acts on the right
    /// message.
    #[test]
    fn resolve_target_on_a_reaction_targets_the_reacted_message() {
        let mut m = msg(9, "");
        m.text = None;
        m.reaction = Some(crate::transport::ReactionInfo {
            reaction: "love".into(),
            added: true,
            target_guid: "REACTED-TO".into(),
            target_text: Some("the reacted message".into()),
        });
        // No target -> the reacted-to message and its text.
        assert_eq!(
            resolve_target(&m, None),
            ("REACTED-TO".into(), "the reacted message".into())
        );
        // The reacted-to guid explicitly -> same.
        assert_eq!(
            resolve_target(&m, Some("REACTED-TO".into())),
            ("REACTED-TO".into(), "the reacted message".into())
        );
        // A history guid -> that message and its text.
        m.history = vec![crate::transport::HistoryMessage {
            sender: Some("alice@example.com".into()),
            text: Some("earlier message".into()),
            guid: "HIST-1".into(),
            timestamp: None,
            is_from_me: false,
            attachments: vec![],
            reaction: None,
            event: None,
        }];
        assert_eq!(
            resolve_target(&m, Some("HIST-1".into())),
            ("HIST-1".into(), "earlier message".into())
        );
    }

    /// An edit/unsend event's default target is the message that was
    /// edited/unsent (not the event envelope itself), so an edit or unsend
    /// without an explicit target_guid acts on the right message.
    #[test]
    fn resolve_target_on_an_event_targets_the_changed_message() {
        let mut m = msg(9, "");
        m.text = None;
        m.guid = Some("EVENT-ENVELOPE".into());
        m.event = Some(crate::transport::MessageEventInfo {
            kind: "unsend".into(),
            target_guid: "UNSNT-MSG".into(),
            added: Vec::new(),
            removed: Vec::new(),
        });
        // No target -> the unsent message.
        assert_eq!(
            resolve_target(&m, None),
            ("UNSNT-MSG".into(), String::new())
        );
        // The target guid explicitly -> same.
        assert_eq!(
            resolve_target(&m, Some("UNSNT-MSG".into())),
            ("UNSNT-MSG".into(), String::new())
        );
        // A different guid -> targets it (history lookup falls back to the
        // event's text, empty here).
        assert_eq!(
            resolve_target(&m, Some("OTHER-MSG".into())),
            ("OTHER-MSG".into(), String::new())
        );
    }

    /// The typing indicator brackets the agent call: started before, stopped
    /// after, so the sender sees the bot "typing" while it works.
    #[tokio::test]
    async fn typing_indicator_brackets_the_agent_call() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fwd = Forwarder::new(
            Arc::new(SlowThenFastAgent),
            Arc::new(RecordingSink { tx }),
        );

        fwd.dispatch(msg(3, "one"));

        // Exactly three events for one message: start, send, stop.
        let mut seen = Vec::new();
        while seen.len() < 3 {
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("timed out")
                .expect("closed");
            seen.push(ev);
        }
        assert_eq!(
            seen,
            vec![
                SinkEvent::TypingStart(3),
                SinkEvent::Send(3, "re: one".into(), vec![]),
                SinkEvent::TypingStop(3),
            ],
            "typing must start before and stop after the agent call"
        );
    }
}
