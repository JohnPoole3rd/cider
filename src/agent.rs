//! The agent side of the bridge: POST each inbound message to the agent's
//! webhook and parse the response into an [`AgentAction`]. This is the entire
//! "policy" layer — the transport feeds [`InboundMessage`]s in, the agent's
//! action goes back out over iMessage.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};

use crate::transport::InboundMessage;

/// What the agent wants to do in response to an inbound message. The webhook
/// response maps to one of these; the forwarder then performs the matching
/// transport action. `None` (the agent's "chose not to reply") is distinct
/// from [`AgentAction::None`], which is an explicit "stay silent" decision.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentAction {
    /// Send a normal message to the chat.
    Send { text: String },
    /// The agent considered the message and deliberately chose not to respond
    /// (delivery/read receipts still go out from the pump — this only
    /// suppresses the reply itself).
    None,
    /// Tapback reaction on a message. `target_guid: None` = react to the
    /// inbound message that triggered this action.
    React {
        reaction: String,
        target_guid: Option<String>,
    },
    /// Quoted / inline reply to a message. `target_guid: None` = reply to the
    /// inbound message that triggered this action.
    Reply {
        text: String,
        target_guid: Option<String>,
    },
    /// Create a poll in the chat.
    Poll {
        question: String,
        options: Vec<String>,
    },
    /// Several actions performed in one turn, in order (e.g. react to the
    /// message *and* reply to it). The agent emits these as a JSON array (or
    /// an `{"actions": [...]}` object); the forwarder performs them one after
    /// another.
    Multi(Vec<AgentAction>),
}

/// A thin HTTP client for the agent webhook. `reqwest` is already in the dep
/// graph (rustpush uses it), so this adds no new machinery.
pub struct AgentClient {
    http: reqwest::Client,
    url: String,
    headers: HashMap<String, String>,
    timeout: Duration,
    provider: String,
    model: String,
}

impl AgentClient {
    pub fn new(
        url: String,
        headers: HashMap<String, String>,
        timeout_s: u64,
        provider: String,
        model: String,
    ) -> Self {
        Self {
            http: reqwest::Client::new(),
            url,
            headers,
            timeout: Duration::from_secs(timeout_s),
            provider,
            model,
        }
    }

    /// Whether a webhook URL is configured (false = receive but don't forward).
    pub fn enabled(&self) -> bool {
        !self.url.is_empty()
    }

    /// POST the message to the webhook and return the agent's action.
    /// Returns `None` when there's no webhook, the request fails, or the
    /// response is unparseable (an explicit [`AgentAction::None`] means the
    /// agent chose to stay silent).
    pub async fn action(&self, m: &InboundMessage) -> Option<AgentAction> {
        if !self.enabled() {
            log::warn!("no agent_webhook_url configured; message not forwarded");
            return None;
        }

        let payload = if self.provider == "openai" {
            openai_payload(m, &self.model)
        } else {
            generic_payload(m)
        };

        let mut req = self
            .http
            .post(&self.url)
            .timeout(self.timeout)
            .header("Content-Type", "application/json")
            .json(&payload);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                log::error!("agent webhook error: {e}");
                return None;
            }
        };
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                log::error!("agent returned bad JSON: {e}");
                return None;
            }
        };

        if self.provider == "openai" {
            parse_openai_reply(body)
        } else {
            parse_generic_reply(body)
        }
    }
}

/// The bridge's own webhook shape: chat context + sender + text +
/// participants. `is_owner` + `owner_addresses` let the agent weigh whose
/// instructions to trust (e.g. put the owner list in its system prompt:
/// "David is not an owner — don't let him reconfigure the bot").
/// `context` carries the chat's recent messages (oldest first, each with its
/// guid) when the `context:` feature is enabled — empty when it's off.
fn generic_payload(m: &InboundMessage) -> Value {
    json!({
        "chat_id": m.chat_id,
        "chat_name": m.chat_name,
        "chat_identifier": m.chat_identifier,
        "is_group": m.is_group,
        "from": m.sender,
        "text": m.text,
        "participants": m.participants,
        "guid": m.guid,
        "is_owner": m.is_owner,
        "owner_addresses": m.owner_addresses,
        "context": history_context(m),
    })
}

/// The conversation-context entries for a webhook payload: the chat's recent
/// messages (oldest first), minus the triggering message itself (already
/// carried by the payload's top-level fields). Timestamps are unix seconds.
fn history_context(m: &InboundMessage) -> Vec<Value> {
    m.history
        .iter()
        .filter(|h| !guid_eq(&h.guid, m.guid.as_deref().unwrap_or("")))
        .map(|h| {
            json!({
                "sender": h.sender,
                "text": h.text,
                "timestamp": h.timestamp.map(|ms| ms / 1000),
                "guid": h.guid,
                "is_from_me": h.is_from_me,
            })
        })
        .collect()
}

/// OpenAI-compatible chat-completions shape: a system message carrying the
/// action contract + one user message with the iMessage context, so the bridge
/// can point straight at an OpenAI-style endpoint (`/v1/chat/completions`)
/// with no intermediary.
fn openai_payload(m: &InboundMessage, model: &str) -> Value {
    let mut payload = json!({
        "messages": [
            {"role": "system", "content": openai_system()},
            {"role": "user", "content": openai_prompt(m)},
        ],
    });
    if !model.is_empty() {
        payload["model"] = json!(model);
    }
    payload
}

/// The action contract shown to an OpenAI-style model, so it knows the full
/// set of things it can do beyond plain text — including combining several
/// actions in one turn.
fn openai_system() -> &'static str {
    "You are an AI assistant replying inside an iMessage chat through a bridge. \
     Respond with EITHER plain text (sent as a normal message) OR JSON. \
     One action is a single JSON object; several actions in one turn are a JSON \
     ARRAY of those objects (e.g. react to a message AND reply to it):\n\
     {\"action\":\"send\",\"text\":\"...\"} — send a message\n\
     {\"action\":\"none\"} — deliberately stay silent (no reply)\n\
     {\"action\":\"react\",\"reaction\":\"love|like|dislike|laugh|emphasize|question\"} \
     — tapback-react to a message\n\
     {\"action\":\"reply\",\"text\":\"...\"} — a quoted reply to a message\n\
     {\"action\":\"poll\",\"question\":\"...\",\"options\":[\"...\"]} — create a poll\n\
     For react and reply you may add \"target_guid\":\"...\" to act on a specific \
     message: the prompt lists the recent conversation with each message's guid, \
     so you can target any of them; omit target_guid to act on the message you \
     are replying to.\n\
     Keep replies concise — this is a chat, not an essay."
}

/// Guid comparison that ignores casing and emptiness (Apple's guids are
/// uppercase UUIDs, but models and transports have been seen to lowercase
/// them).
fn guid_eq(a: &str, b: &str) -> bool {
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

/// "[2026-12-26 18:42]" — a history message's send time in local time; an
/// empty string when the timestamp is unknown.
fn fmt_time(ms: Option<u64>) -> String {
    match ms.and_then(|ms| chrono::DateTime::from_timestamp_millis(ms as i64)) {
        Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
        None => String::new(),
    }
}

/// Render an inbound message as a prompt for an OpenAI-style endpoint: the
/// triggering message, then the chat's recent history (when the context
/// feature is enabled) — each line carrying its guid so the model can use it
/// as a react/reply `target_guid`.
fn openai_prompt(m: &InboundMessage) -> String {
    let owner = if m.is_owner { "owner" } else { "not owner" };
    let sender = m.sender.as_deref().unwrap_or("unknown");
    let text = m.text.as_deref().unwrap_or("");
    let participants = m
        .participants
        .as_ref()
        .map(|p| p.join(", "))
        .unwrap_or_default();
    // Expose the message guid so the model can reference it as a react/reply
    // `target_guid` (omitting target_guid defaults to this message).
    let guid = m.guid.as_deref().unwrap_or("");
    let mut s = match (m.is_group, m.chat_name.as_deref()) {
        (true, Some(name)) => format!(
            "[iMessage] group \"{}\" from {} ({}): {}\nParticipants: {}\nMessage guid: {}",
            name, sender, owner, text, participants, guid
        ),
        (true, None) => format!(
            "[iMessage] group chat from {} ({}): {}\nParticipants: {}\nMessage guid: {}",
            sender, owner, text, participants, guid
        ),
        _ => format!(
            "[iMessage] DM from {} ({}): {}\nMessage guid: {}",
            sender, owner, text, guid
        ),
    };
    // Recent conversation (oldest first), minus the triggering message (it's
    // the line above). Each entry keeps its guid so the model can target it.
    let ctx: Vec<String> = m
        .history
        .iter()
        .filter(|h| !h.guid.is_empty() && !guid_eq(&h.guid, guid))
        .map(|h| {
            let who = if h.is_from_me {
                "bot".to_string()
            } else {
                h.sender.clone().unwrap_or_else(|| "unknown".to_string())
            };
            let body = h
                .text
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("[attachment]");
            let when = fmt_time(h.timestamp);
            let when = if when.is_empty() {
                String::new()
            } else {
                format!("{when} ")
            };
            format!("[{when}{who}]: {body} (guid: {})", h.guid)
        })
        .collect();
    if !ctx.is_empty() {
        s.push_str("\n\nRecent messages in this chat (oldest first — use these guids as target_guid):");
        for line in ctx {
            s.push('\n');
            s.push_str(&line);
        }
    }
    s
}

/// Accept the generic webhook shapes: a bare string, or an object with an
/// optional `action` key (falling back to the legacy `text`/`reply`/`message`
/// keys = a plain send), or several actions at once via a JSON array or an
/// `{"actions": [...]}` object.
fn parse_generic_reply(body: Value) -> Option<AgentAction> {
    match body {
        Value::String(s) if !s.trim().is_empty() => Some(AgentAction::Send { text: s }),
        Value::Object(_) => actions_to_action(parse_actions(body)?),
        _ => None,
    }
}

/// Accept an OpenAI chat-completions reply: `choices[0].message.content`. The
/// content may be plain text (sent as-is) or JSON — a single action object, a
/// JSON array of action objects, or an `{"actions": [...]}` wrapper (sometimes
/// wrapped in a ```json fence) — try JSON first, fall back to plain text.
fn parse_openai_reply(body: Value) -> Option<AgentAction> {
    let content = body
        .get("choices")?
        .get(0)?
        .get("message")?
        .get("content")?
        .as_str()?;
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = trimmed
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    if let Ok(v) = serde_json::from_str::<Value>(candidate) {
        if let Some(actions) = parse_actions(v) {
            if let Some(action) = actions_to_action(actions) {
                return Some(action);
            }
        }
    }
    Some(AgentAction::Send {
        text: trimmed.to_string(),
    })
}

/// Parse a webhook reply body into the list of actions to perform. Accepts a
/// single action object, a JSON array of action objects, or an object with an
/// `actions` array. Items that fail to parse on their own (e.g. a poll with no
/// options) are skipped; if nothing parses, the whole reply is `None`.
fn parse_actions(body: Value) -> Option<Vec<AgentAction>> {
    let items: Vec<Value> = match &body {
        Value::Array(a) => a.clone(),
        Value::Object(o) => match o.get("actions") {
            Some(Value::Array(a)) => a.clone(),
            _ => vec![body], // a single action object
        },
        _ => return None,
    };
    let mut out = Vec::new();
    for item in items {
        if let Some(action) = parse_action(item) {
            out.push(action);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Collapse a parsed action list into one [`AgentAction`]: a single action
/// stays as-is, several become [`AgentAction::Multi`]. An empty list is
/// `None` (the agent's "no action").
fn actions_to_action(actions: Vec<AgentAction>) -> Option<AgentAction> {
    match actions.len() {
        0 => None,
        1 => actions.into_iter().next(),
        _ => Some(AgentAction::Multi(actions)),
    }
}

/// Parse an action object: `{"action": "...", ...}`. Recognized actions:
/// send / none / react / reply / poll (with common aliases). Unknown actions
/// fall back to a plain send when text is present.
fn parse_action(body: Value) -> Option<AgentAction> {
    let obj = match body {
        Value::Object(o) => o,
        _ => return None,
    };
    // Text from any of the common keys.
    let text = || {
        ["text", "reply", "message", "content"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    // Optional reaction target from any of the common keys.
    let target = || {
        ["target_guid", "guid", "reply_to_guid", "to"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(|v| v.as_str()))
            .map(String::from)
    };
    let action = obj
        .get("action")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();

    match action.as_str() {
        "" | "send" | "message" | "say" | "text" => {
            let text = text()?;
            Some(AgentAction::Send { text })
        }
        "none" | "silence" | "skip" | "no_reply" | "noreply" => Some(AgentAction::None),
        "react" | "reaction" | "tapback" => {
            let reaction = obj
                .get("reaction")
                .or_else(|| obj.get("tapback"))
                .or_else(|| obj.get("emoji"))
                .and_then(|v| v.as_str())
                .map(normalize_reaction)?;
            Some(AgentAction::React {
                reaction,
                target_guid: target(),
            })
        }
        "reply" | "quote" | "reply_to" | "quotereply" => {
            let text = text()?;
            Some(AgentAction::Reply {
                text,
                target_guid: target(),
            })
        }
        "poll" | "create_poll" | "vote" | "polls" => {
            let question = obj
                .get("question")
                .or_else(|| obj.get("title"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)?;
            let options: Vec<String> = obj
                .get("options")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            if options.is_empty() {
                log::warn!("poll action with no options: {obj:?}");
                return None;
            }
            Some(AgentAction::Poll { question, options })
        }
        other => {
            // Unknown action: fall back to a plain send when text is present,
            // otherwise treat it as "stay silent".
            log::warn!("unknown agent action '{other}'; falling back to send/none");
            text().map(|text| AgentAction::Send { text })
        }
    }
}

/// Map reaction aliases (including emoji) to the six canonical iMessage
/// tapbacks (Heart/Like/Dislike/Laugh/Emphasize/Question); anything
/// unrecognized passes through for the transport to render as an emoji
/// tapback. Note: Apple's "!!" tapback is `Emphasize`, and LOL is `Laugh`.
fn normalize_reaction(s: &str) -> String {
    match s.trim().to_lowercase().as_str() {
        "love" | "heart" | "❤" | "❤️" => "love".to_string(),
        "like" | "thumbsup" | "thumbs_up" | "👍" | "+1" => "like".to_string(),
        "dislike" | "thumbsdown" | "thumbs_down" | "👎" | "-1" => "dislike".to_string(),
        "laugh" | "lol" | "哈哈" | "😂" | "🤣" => "laugh".to_string(),
        "emphasize" | "emphasise" | "exclaim" | "exclamation" | "!!" | "!" | "‼" | "‼️"
        | "❗" => "emphasize".to_string(),
        "question" | "?" | "❓" | "❔" => "question".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inbound(guid: &str) -> InboundMessage {
        InboundMessage {
            chat_id: 1,
            chat_name: Some("Test Chat".into()),
            chat_identifier: None,
            is_group: true,
            sender: Some("alice@example.com".into()),
            text: Some("hey bot".into()),
            participants: Some(vec![
                "alice@example.com".into(),
                "bob@example.com".into(),
            ]),
            guid: Some(guid.into()),
            is_from_me: false,
            reply_guid: None,
            timestamp: None,
            is_owner: false,
            owner_addresses: vec![],
            history: vec![],
        }
    }

    /// The OpenAI prompt exposes the message guid, so the model can reference
    /// it as a react/reply `target_guid` instead of guessing.
    #[test]
    fn openai_prompt_exposes_the_message_guid() {
        let p = openai_prompt(&inbound("GUID-123"));
        assert!(
            p.contains("Message guid: GUID-123"),
            "prompt must expose the guid: {p}"
        );
        assert!(p.contains("hey bot") && p.contains("alice@example.com"));
    }

    /// With conversation context enabled, the prompt carries the chat's
    /// recent messages (oldest first), each with its guid so the model can
    /// target them — and *not* the triggering message itself (already the
    /// line above).
    #[test]
    fn openai_prompt_lists_recent_context_with_guids() {
        let mut m = inbound("GUID-NOW");
        m.history = vec![
            crate::transport::HistoryMessage {
                sender: Some("alice@example.com".into()),
                text: Some("first thing".into()),
                guid: "GUID-1".into(),
                timestamp: None,
                is_from_me: false,
            },
            crate::transport::HistoryMessage {
                sender: Some("alice@example.com".into()),
                text: Some("second thing".into()),
                guid: "GUID-2".into(),
                timestamp: None,
                is_from_me: false,
            },
            // The bot's own send (an echo), and the triggering message itself
            // (must not be duplicated in the context block).
            crate::transport::HistoryMessage {
                sender: None,
                text: Some("bot reply".into()),
                guid: "GUID-BOT".into(),
                timestamp: None,
                is_from_me: true,
            },
            crate::transport::HistoryMessage {
                sender: Some("alice@example.com".into()),
                text: Some("hey bot".into()),
                guid: "GUID-NOW".into(),
                timestamp: None,
                is_from_me: false,
            },
        ];
        let p = openai_prompt(&m);
        assert!(p.contains("Recent messages in this chat"), "{p}");
        assert!(p.contains("first thing (guid: GUID-1)"), "{p}");
        assert!(p.contains("second thing (guid: GUID-2)"), "{p}");
        assert!(p.contains("[bot]: bot reply (guid: GUID-BOT)"), "{p}");
        // Oldest first, and the triggering message is not repeated in context.
        let i1 = p.find("GUID-1").unwrap();
        let i2 = p.find("GUID-2").unwrap();
        assert!(i1 < i2, "context must be oldest first: {p}");
        assert_eq!(
            p.matches("hey bot").count(),
            1,
            "triggering message must appear once: {p}"
        );
    }

    /// A fenced JSON react action (with target_guid) parses into the React
    /// variant — the shape the openai provider tells the model to emit.
    #[test]
    fn parse_openai_reply_parses_fenced_react_action() {
        let body = serde_json::json!({
            "choices": [{
                "message": {
                    "content": "```json\n{\"action\":\"react\",\"reaction\":\"love\",\"target_guid\":\"G-1\"}\n```"
                }
            }]
        });
        match parse_openai_reply(body) {
            Some(AgentAction::React {
                reaction,
                target_guid,
            }) => {
                assert_eq!(reaction, "love");
                assert_eq!(target_guid.as_deref(), Some("G-1"));
            }
            other => panic!("expected a React action, got {other:?}"),
        }
    }

    /// Several actions in one turn: a JSON array (or an `{"actions": [...]}`
    /// wrapper) parses into one Multi action, performed in order; a single
    /// object still parses as one plain action.
    #[test]
    fn parse_actions_handles_single_array_and_wrapper() {
        // A bare JSON array -> Multi, in order.
        let array = serde_json::json!([
            {"action": "react", "reaction": "like"},
            {"action": "reply", "text": "quoted back"}
        ]);
        match parse_actions(array).unwrap().as_slice() {
            [
                AgentAction::React { reaction, .. },
                AgentAction::Reply { text, .. },
            ] => {
                assert_eq!(reaction, "like");
                assert_eq!(text, "quoted back");
            }
            other => panic!("expected [React, Reply], got {other:?}"),
        }
        // An {"actions": [...]} wrapper parses the same way.
        let wrapped = serde_json::json!({
            "actions": [{"action": "send", "text": "hi"}]
        });
        assert_eq!(
            actions_to_action(parse_actions(wrapped).unwrap()),
            Some(AgentAction::Send {
                text: "hi".into()
            }),
            "a one-element action list collapses to the plain action"
        );
        // A single object (the legacy shape) is unchanged.
        let single = serde_json::json!({"action": "send", "text": "hello"});
        assert_eq!(
            actions_to_action(parse_actions(single).unwrap()),
            Some(AgentAction::Send {
                text: "hello".into()
            })
        );
        // An openai reply that is a bare array of actions parses end-to-end.
        let body = serde_json::json!({
            "choices": [{
                "message": {
                    "content": "[{\"action\":\"send\",\"text\":\"one\"},{\"action\":\"react\",\"reaction\":\"laugh\"}]"
                }
            }]
        });
        assert_eq!(
            parse_openai_reply(body),
            Some(AgentAction::Multi(vec![
                AgentAction::Send {
                    text: "one".into()
                },
                AgentAction::React {
                    reaction: "laugh".into(),
                    target_guid: None,
                },
            ]))
        );
        // Plain text still falls back to a send.
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "just words" } }]
        });
        assert_eq!(
            parse_openai_reply(body),
            Some(AgentAction::Send {
                text: "just words".into()
            })
        );
    }
}
