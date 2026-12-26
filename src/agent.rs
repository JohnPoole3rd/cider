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
    })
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
/// set of things it can do beyond plain text.
fn openai_system() -> &'static str {
    "You are an AI assistant replying inside an iMessage chat through a bridge. \
     Respond with EITHER plain text (sent as a normal message) OR a single JSON \
     object — no prose around it — choosing one action:\n\
     {\"action\":\"send\",\"text\":\"...\"} — send a message\n\
     {\"action\":\"none\"} — deliberately stay silent (no reply)\n\
     {\"action\":\"react\",\"reaction\":\"love|like|dislike|laugh|emphasize|question\"} \
     — tapback-react to a message\n\
     {\"action\":\"reply\",\"text\":\"...\"} — a quoted reply to a message\n\
     {\"action\":\"poll\",\"question\":\"...\",\"options\":[\"...\"]} — create a poll\n\
     For react and reply you may add \"target_guid\":\"...\" to act on a specific \
     message; omit it to act on the message given in the user prompt. \
     Keep replies concise — this is a chat, not an essay."
}

/// Render an inbound message as a prompt line for an OpenAI-style endpoint.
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
    match (m.is_group, m.chat_name.as_deref()) {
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
    }
}

/// Accept the generic webhook shapes: a bare string, or an object with an
/// optional `action` key (falling back to the legacy `text`/`reply`/`message`
/// keys = a plain send).
fn parse_generic_reply(body: Value) -> Option<AgentAction> {
    match body {
        Value::String(s) if !s.trim().is_empty() => Some(AgentAction::Send { text: s }),
        Value::Object(_) => parse_action(body),
        _ => None,
    }
}

/// Accept an OpenAI chat-completions reply: `choices[0].message.content`. The
/// content may be plain text (sent as-is) or a JSON action object (sometimes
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
        if let Some(action) = parse_action(v) {
            return Some(action);
        }
    }
    Some(AgentAction::Send {
        text: trimmed.to_string(),
    })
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
}
