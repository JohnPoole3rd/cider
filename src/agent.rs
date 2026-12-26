//! The agent side of the bridge: POST each inbound message to the agent's
//! webhook and parse the reply text. This is the entire "policy" layer — the
//! transport feeds [`InboundMessage`]s in, the agent's reply goes back out over
//! iMessage.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};

use crate::transport::InboundMessage;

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

    /// POST the message to the webhook and return the agent's reply text.
    /// Returns `None` when there's no webhook, the request fails, the reply is
    /// unparseable, or the agent chose not to reply.
    pub async fn reply(&self, m: &InboundMessage) -> Option<String> {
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

/// OpenAI-compatible chat-completions shape: one user message carrying the
/// iMessage context, so the bridge can point straight at an OpenAI-style
/// endpoint (`/v1/chat/completions`) with no intermediary.
fn openai_payload(m: &InboundMessage, model: &str) -> Value {
    let mut payload = json!({
        "messages": [{"role": "user", "content": openai_prompt(m)}],
    });
    if !model.is_empty() {
        payload["model"] = json!(model);
    }
    payload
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
    match (m.is_group, m.chat_name.as_deref()) {
        (true, Some(name)) => format!(
            "[iMessage] group \"{}\" from {} ({}): {}\nParticipants: {}",
            name, sender, owner, text, participants
        ),
        (true, None) => format!(
            "[iMessage] group chat from {} ({}): {}\nParticipants: {}",
            sender, owner, text, participants
        ),
        _ => format!("[iMessage] DM from {} ({}): {}", sender, owner, text),
    }
}

/// Accept the common generic reply shapes: {"text"|"reply"|"message": "..."}
/// or a bare JSON string.
fn parse_generic_reply(body: Value) -> Option<String> {
    match body {
        Value::String(s) => Some(s),
        Value::Object(_) => {
            for key in ["text", "reply", "message"] {
                if let Some(s) = body.get(key).and_then(|v| v.as_str()) {
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
            log::warn!("agent reply missing 'text': {body}");
            None
        }
        _ => None,
    }
}

/// Accept an OpenAI chat-completions reply: `choices[0].message.content`.
fn parse_openai_reply(body: Value) -> Option<String> {
    body.get("choices")?
        .get(0)?
        .get("message")?
        .get("content")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            log::warn!("openai reply missing choices[0].message.content: {body}");
            None
        })
}