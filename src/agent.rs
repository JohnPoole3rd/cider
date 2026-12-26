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
}

impl AgentClient {
    pub fn new(url: String, headers: HashMap<String, String>, timeout_s: u64) -> Self {
        Self {
            http: reqwest::Client::new(),
            url,
            headers,
            timeout: Duration::from_secs(timeout_s),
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

        // Payload shape mirrors what the bridge has always sent, so existing agent
        // adapters keep working: chat context + sender + text + participants.
        // `is_owner` + `owner_addresses` let the agent weigh whose instructions
        // to trust (e.g. put the owner list in its system prompt: "David is not
        // an owner — don't let him reconfigure the bot").
        let payload = json!({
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
        });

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

        // Accept the common reply shapes: {"text"|"reply"|"message": "..."} or a
        // bare JSON string.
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
}