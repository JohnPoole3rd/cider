//! Ordered message dispatch: the bridge's "receive -> ask the agent -> reply"
//! pipeline, with one ordering guarantee that matters for a busy group chat:
//! **a burst of messages is answered in the order it arrived.**
//!
//! The naive design (`tokio::spawn` per message) lets every message's webhook
//! call run concurrently, so replies go out in whatever order the agent happens
//! to finish them — a slow first message gets answered *after* the fast ones
//! that followed it. [`Forwarder`] instead keeps a per-chat queue: a chat's
//! messages are processed strictly one at a time (reply awaited + sent before
//! the next is taken), while *different* chats run in parallel and never block
//! each other.
//!
//! The agent and the reply sink are traits so the ordering logic can be unit
//! tested with mocks (varying "typing" latency) without a live Apple session.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::agent::AgentClient;
use crate::engagement::EngagementGate;
use crate::transport::{ImessageTransport, InboundMessage};

/// The agent side of dispatch: hand it the inbound message, get back the reply
/// text to send (`None` = the agent chose not to reply / the webhook failed).
#[async_trait]
pub trait Agent: Send + Sync {
    async fn reply(&self, m: &InboundMessage) -> Option<String>;
}

/// The transport side of dispatch: send a reply and record that the bot talked.
#[async_trait]
pub trait ReplySink: Send + Sync {
    /// Send `text` to the chat; returns the sent message's guid.
    async fn send_reply(&self, chat_id: i64, text: String) -> Result<String>;
    /// Record that the bot sent a message to this chat. Keeps the engagement
    /// gate's conversation window open and enables inline-reply-to-bot
    /// detection on the next inbound message.
    fn note_bot_send(&self, chat_id: i64, guid: &str, when: Instant);
}

/// Dispatches already-gated inbound messages to the agent and sends the replies.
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
    /// handled in arrival order — the worker awaits the agent's reply and sends
    /// it before taking the next, so a burst is answered in the order it came in
    /// even while the agent is still "typing".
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
                        m.text
                            .as_deref()
                            .unwrap_or("")
                            .chars()
                            .take(80)
                            .collect::<String>()
                    );
                    if let Some(reply) = agent.reply(&m).await {
                        match sink.send_reply(m.chat_id, reply).await {
                            Ok(guid) => {
                                log::info!("replied to {}", chat);
                                sink.note_bot_send(m.chat_id, &guid, Instant::now());
                            }
                            Err(e) => log::error!("send failed: {e:#}"),
                        }
                    }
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

// ------------------------------------------------------------------ real impls

/// The production [`Agent`]: the webhook client, unchanged.
#[async_trait]
impl Agent for AgentClient {
    async fn reply(&self, m: &InboundMessage) -> Option<String> {
        AgentClient::reply(self, m).await
    }
}

/// The production [`ReplySink`]: sends over iMessage via the transport and keeps
/// the engagement gate's conversation window open.
pub struct TransportSink {
    transport: Arc<ImessageTransport>,
    gate: Arc<std::sync::Mutex<EngagementGate>>,
}

impl TransportSink {
    pub fn new(
        transport: Arc<ImessageTransport>,
        gate: Arc<std::sync::Mutex<EngagementGate>>,
    ) -> Self {
        Self { transport, gate }
    }
}

#[async_trait]
impl ReplySink for TransportSink {
    async fn send_reply(&self, chat_id: i64, text: String) -> Result<String> {
        self.transport.send_reply(chat_id, text).await
    }

    fn note_bot_send(&self, chat_id: i64, guid: &str, when: Instant) {
        self.gate.lock().unwrap().note_bot_send(chat_id, guid, when);
    }
}

// ---------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Mock agent that replies to everything, but with *decreasing* latency as
    /// messages arrive. An unordered dispatch would send the later (faster)
    /// replies first — i.e. out of order — so this mock makes the ordering
    /// guarantee actually testable rather than accidentally true.
    struct SlowThenFastAgent;

    #[async_trait]
    impl Agent for SlowThenFastAgent {
        async fn reply(&self, m: &InboundMessage) -> Option<String> {
            let text = m.text.clone().unwrap_or_default();
            let delay_ms = match text.as_str() {
                "one" => 200,
                "two" => 150,
                "three" => 100,
                _ => 50,
            };
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            Some(format!("re: {text}"))
        }
    }

    /// Mock sink: forwards every (chat_id, text) to a channel in send order so
    /// the test can assert the exact sequence deterministically (no sleeps).
    struct RecordingSink {
        tx: mpsc::UnboundedSender<(i64, String)>,
    }

    #[async_trait]
    impl ReplySink for RecordingSink {
        async fn send_reply(&self, chat_id: i64, text: String) -> Result<String> {
            let guid = format!("guid-{}", text.len());
            let _ = self.tx.send((chat_id, text));
            Ok(guid)
        }

        fn note_bot_send(&self, _chat_id: i64, _guid: &str, _when: Instant) {}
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
            is_owner: false,
            owner_addresses: vec![],
        }
    }

    /// The core guarantee: a burst of messages to one chat is answered in
    /// arrival order, even though the agent's "typing" time varies per message.
    #[tokio::test]
    async fn replies_are_sent_in_arrival_order_within_a_chat() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fwd = Forwarder::new(Arc::new(SlowThenFastAgent), Arc::new(RecordingSink { tx }));

        // Four messages to the same chat, back-to-back. Lat decreasing:
        // one=200ms, two=150ms, three=100ms, four=50ms.
        for text in ["one", "two", "three", "four"] {
            fwd.dispatch(msg(42, text));
        }

        // Collect exactly four sends in the order the sink received them.
        let mut got = Vec::new();
        for _ in 0..4 {
            let (chat_id, text) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("timed out waiting for replies")
                .expect("sink channel closed early");
            got.push((chat_id, text));
        }

        let texts: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(
            texts,
            vec!["re: one", "re: two", "re: three", "re: four"],
            "replies must be sent in arrival order, not in whatever order the agent finishes typing"
        );
        assert!(
            got.iter().all(|(c, _)| *c == 42),
            "every reply must route back to the originating chat"
        );
    }

    /// Different chats are independent: each keeps its own arrival order, and
    /// they interleave freely without blocking one another.
    #[tokio::test]
    async fn messages_to_different_chats_are_answered_independently() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut fwd = Forwarder::new(Arc::new(SlowThenFastAgent), Arc::new(RecordingSink { tx }));

        // Two chats, interleaved on arrival.
        fwd.dispatch(msg(1, "a1"));
        fwd.dispatch(msg(2, "b1"));
        fwd.dispatch(msg(1, "a2"));
        fwd.dispatch(msg(2, "b2"));

        let mut got = Vec::new();
        for _ in 0..4 {
            let (chat_id, text) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("timed out waiting for replies")
                .expect("sink channel closed early");
            got.push((chat_id, text));
        }

        // Within each chat, arrival order is preserved; across chats, order is
        // unconstrained (they run in parallel).
        let chat1: Vec<&str> = got.iter().filter(|(c, _)| *c == 1).map(|(_, t)| t.as_str()).collect();
        let chat2: Vec<&str> = got.iter().filter(|(c, _)| *c == 2).map(|(_, t)| t.as_str()).collect();
        assert_eq!(chat1, vec!["re: a1", "re: a2"], "chat 1 keeps its arrival order");
        assert_eq!(chat2, vec!["re: b1", "re: b2"], "chat 2 keeps its arrival order");
    }
}