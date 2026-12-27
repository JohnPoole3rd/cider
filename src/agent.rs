//! The agent side of the bridge: POST each inbound message to the agent's
//! webhook and parse the response into an [`AgentAction`]. This is the entire
//! "policy" layer — the transport feeds [`InboundMessage`]s in, the agent's
//! action goes back out over iMessage.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Value};

use crate::transport::{AttachmentInfo, HistoryMessage, InboundMessage, Mention};

/// What the agent wants to do in response to an inbound message. The webhook
/// response maps to one of these; the forwarder then performs the matching
/// transport action. `None` (the agent's "chose not to reply") is distinct
/// from [`AgentAction::None`], which is an explicit "stay silent" decision.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentAction {
    /// Send a normal message to the chat. `mentions` highlight @substrings of
    /// the text as tappable mentions (each becomes a wire-level mention part
    /// carrying the person's address); empty = a plain message.
    Send {
        text: String,
        mentions: Vec<Mention>,
    },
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
    /// inbound message that triggered this action. `mentions` works as on
    /// [`AgentAction::Send`].
    Reply {
        text: String,
        mentions: Vec<Mention>,
        target_guid: Option<String>,
    },
    /// Edit a message in place: replace its content with new text (and
    /// optional @mentions). The message keeps its guid. `target_guid: None` =
    /// edit the message that triggered this action.
    Edit {
        text: String,
        mentions: Vec<Mention>,
        target_guid: Option<String>,
    },
    /// Unsend (remove) a message from the chat. `target_guid: None` = unsend
    /// the message that triggered this action.
    Unsend {
        target_guid: Option<String>,
    },
    /// Create a poll in the chat.
    Poll {
        question: String,
        options: Vec<String>,
    },
    /// Share the bot's generated contact card (vCard) in the chat, so the
    /// sender can save the bot with one tap. The card is built by the bridge
    /// from its `vcard:` config + the bot's own signed-in address.
    VCard,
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
    extra_context: String,
}

impl AgentClient {
    pub fn new(
        url: String,
        headers: HashMap<String, String>,
        timeout_s: u64,
        provider: String,
        model: String,
        extra_context: String,
    ) -> Self {
        Self {
            http: reqwest::Client::new(),
            url,
            headers,
            timeout: Duration::from_secs(timeout_s),
            provider,
            model,
            extra_context,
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
            openai_payload(m, &self.model, &self.extra_context)
        } else {
            generic_payload(m, &self.extra_context)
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
        let text = match resp.text().await {
            Ok(t) => t,
            Err(e) => {
                log::error!("agent webhook error: {e}");
                return None;
            }
        };
        // Lenient parse: a webhook reply may carry raw newlines inside its
        // JSON strings, which strict parsing rejects.
        let body = match parse_json_lenient(&text) {
            Some(v) => v,
            None => {
                log::error!("agent reply is not valid JSON");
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
/// `reaction` is set when the trigger is a tapback (text is then null);
/// `event` is set when the trigger is a message event (someone editing or
/// unsending a message): `kind` is "edit"|"unsend", `target_guid` the guid of
/// the changed message, and for edits `text` carries its new content;
/// `attachments` carries the message's images/files (image/audio ones include
/// base64 bytes in `data_base64`); `extra_context` carries the config's
/// standing instructions (empty string when unset).
fn generic_payload(m: &InboundMessage, extra_context: &str) -> Value {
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
        "reaction": m.reaction,
        "event": m.event,
        "attachments": m.attachments,
        "extra_context": extra_context,
    })
}

/// The conversation-context entries for a webhook payload: the chat's recent
/// messages (oldest first), minus the triggering message itself (already
/// carried by the payload's top-level fields). Timestamps are unix seconds.
/// Entries can be plain messages, attachment-only messages, or tapback
/// reactions (`reaction` set, `text` null); attachment context is metadata
/// only (no base64 bytes — those ride on the triggering message).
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
                "reaction": h.reaction,
                "event": h.event,
                "attachments": h.attachments,
            })
        })
        .collect()
}

/// OpenAI-compatible chat-completions shape: a system message carrying the
/// action contract + the config's standing `extra_context` (when set) + one
/// user message with the iMessage context, so the bridge can point straight
/// at an OpenAI-style endpoint (`/v1/chat/completions`) with no intermediary.
fn openai_payload(m: &InboundMessage, model: &str, extra_context: &str) -> Value {
    // Standing instructions ride in the system message after the action
    // contract, so every call sees them without the caller repeating them.
    let mut system = String::from(openai_system());
    if !extra_context.trim().is_empty() {
        system.push_str("\n\n");
        system.push_str(extra_context.trim());
    }
    let mut payload = json!({
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": openai_user_content(m)},
        ],
    });
    if !model.is_empty() {
        payload["model"] = json!(model);
    }
    payload
}

/// The user message's content. A plain string when no attachment carries
/// inline bytes (text-only endpoints stay happy); an array of parts when one
/// does — the text prompt first, then one part per inline attachment: images
/// as `image_url` data URLs, audio as `input_audio` (the OpenAI-compatible
/// multimodal shapes). Attachments without bytes (oversized or non-media
/// files) stay described in the text prompt only.
fn openai_user_content(m: &InboundMessage) -> Value {
    let parts: Vec<Value> = m
        .attachments
        .iter()
        .filter_map(|a| {
            let b64 = a.data_base64.as_deref()?;
            if a.mime.starts_with("image/") {
                Some(json!({
                    "type": "image_url",
                    "image_url": {"url": format!("data:{};base64,{}", a.mime, b64)},
                }))
            } else if a.mime.starts_with("audio/") {
                Some(json!({
                    "type": "input_audio",
                    "input_audio": {"data": b64, "format": audio_format(&a.mime)},
                }))
            } else {
                None
            }
        })
        .collect();
    if parts.is_empty() {
        return Value::String(openai_prompt(m));
    }
    let mut all = vec![json!({"type": "text", "text": openai_prompt(m)})];
    all.extend(parts);
    Value::Array(all)
}

/// The `input_audio` format tag for a mime: the subtype, with the common
/// iMessage quirks mapped (audio/mpeg -> mp3, audio/x-m4a -> m4a).
fn audio_format(mime: &str) -> String {
    match mime.split('/').nth(1).unwrap_or("m4a") {
        "mpeg" | "mp3" => "mp3",
        "x-m4a" | "m4a" => "m4a",
        "mp4" => "mp4",
        "wav" | "x-wav" => "wav",
        other => other,
    }
    .to_string()
}

/// The action contract shown to an OpenAI-style model, so it knows the full
/// set of things it can do beyond plain text — including combining several
/// actions in one turn.
fn openai_system() -> &'static str {
    "You are an AI assistant replying inside an iMessage chat through a bridge. \
     Respond with EITHER plain text (sent as a normal message) OR JSON. \
     One action is a single JSON object; several actions in one turn are a JSON \
     ARRAY of those objects (e.g. react to a message AND reply to it):\n\
     {\"action\":\"send\",\"text\":\"...\",\"mentions\":[{\"text\":\"@John\",\"address\":\"john@example.com\"}]} \
     — send a plain message (the default — prefer this); \"mentions\" optionally \
     highlights @substrings of the text as tappable mentions (each entry: the \
     literal \"text\" to highlight + the person's \"address\" from the \
     participant list)\n\
     {\"action\":\"none\"} — deliberately stay silent (no reply)\n\
     {\"action\":\"react\",\"reaction\":\"...\"} — tapback-react to a message: one of \
     love|like|dislike|laugh|emphasize|question, or any emoji (e.g. 👍, 🔥, ❤️)\n\
     {\"action\":\"reply\",\"text\":\"...\"} — a QUOTED reply; use it only when quoting \
     the target adds clarity (answering one specific message in a busy group, or the \
     sender asked for a quote) — in a 1:1 chat a plain send is almost always better\n\
     {\"action\":\"edit\",\"text\":\"...\"} — edit a message in place (replace its \
     content with new text); use it to fix or improve a message you already sent \
     — the message keeps its guid\n\
     {\"action\":\"unsend\"} — remove a message from the chat (e.g. one you sent \
     that no longer fits)\n\
     {\"action\":\"poll\",\"question\":\"...\",\"options\":[\"...\"]} — create a poll\n\
     {\"action\":\"vcard\"} — share the bot's contact card (vCard) so the sender can save it; use when someone asks who or what the bot is, or how to reach it\n\
     For react, reply, edit, and unsend you may add \"target_guid\":\"...\" to act \
     on a specific message: the prompt lists the recent conversation with each \
     message's guid, so you can target any of them; omit target_guid to act on \
     the message you are replying to.\n\
     Rules:\n\
     - To DO something (react, quote-reply, edit, unsend, poll, share a card, \
     stay silent), emit that JSON action — never just describe what you did in \
     plain text. Plain text is only for ordinary chat replies. (Messaging \
     \"Unsent!\" does nothing; {\"action\":\"unsend\",...} actually removes it.)\n\
     - The recent-messages list shows your own past messages as [bot] with \
     their guids — when someone asks you to fix, change, or remove one of your \
     messages, emit edit / unsend with that message's target_guid.\n\
     - The triggering message may also be a tapback reaction (someone reacting \
     to a message instead of writing one) or a message event (someone EDITING \
     or UNSENDING a message) — the prompt says what happened and to which \
     message; you may act on it (react / reply / edit / unsend) or stay silent.\n\
     - Images and voice messages arrive with their bytes inline (image_url / \
     input_audio content parts) — look at them before replying; other \
     attachments (files, oversized media) are described in the text by name, \
     type, and size.\n\
     - In JSON strings, escape line breaks as \\n — a literal newline makes \
     the JSON invalid.\n\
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

/// Human-readable size for the prompt ("850 B", "240 KB", "1.2 MB").
fn fmt_size(bytes: usize) -> String {
    const KB: usize = 1024;
    const MB: usize = KB * 1024;
    if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{} KB", bytes / KB)
    } else {
        format!("{} B", bytes)
    }
}

/// A one-line description of an attachment for the prompt: its file name (or
/// a mime-derived label) plus type and size, so a text-only model can still
/// acknowledge / comment on what was sent.
fn attachment_desc(a: &AttachmentInfo) -> String {
    let label = a.name.clone().unwrap_or_else(|| {
        match a.mime.split('/').next().unwrap_or("file") {
            "image" => "image".to_string(),
            "audio" => "voice message".to_string(),
            "video" => "video".to_string(),
            _ => "file".to_string(),
        }
    });
    format!("{label} ({}, {})", a.mime, fmt_size(a.size))
}

/// What a history entry "says", for the prompt's context lines: its text, or
/// a description of its attachments, or what it reacted.
fn history_body(h: &HistoryMessage) -> String {
    if let Some(r) = &h.reaction {
        let verb = if r.added { "reacted" } else { "removed reaction" };
        match r.target_text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            Some(t) => format!("{verb} {} to \"{t}\"", r.reaction),
            None => format!("{verb} {} to a message", r.reaction),
        }
    } else if let Some(ev) = &h.event {
        if ev.kind == "edit" {
            format!(
                "edited a message to \"{}\"",
                h.text.as_deref().unwrap_or("").trim()
            )
        } else {
            "unsent a message".to_string()
        }
    } else if let Some(text) = h.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        text.to_string()
    } else if !h.attachments.is_empty() {
        let descs: Vec<String> = h.attachments.iter().map(attachment_desc).collect();
        format!("sent {}", descs.join(", "))
    } else {
        "[attachment]".to_string()
    }
}

/// Render an inbound message as a prompt for an OpenAI-style endpoint: the
/// triggering message (text, attachments, or a tapback reaction), then the
/// chat's recent history (when the context feature is enabled) — each line
/// carrying its guid so the model can use it as a react/reply `target_guid`.
fn openai_prompt(m: &InboundMessage) -> String {
    let owner = if m.is_owner { "owner" } else { "not owner" };
    let sender = m.sender.as_deref().unwrap_or("unknown");
    let participants = m
        .participants
        .as_ref()
        .map(|p| p.join(", "))
        .unwrap_or_default();
    // Expose the message guid so the model can reference it as a react/reply
    // `target_guid` (omitting target_guid defaults to this message — or, for
    // a reaction trigger, to the reacted-to message).
    let guid = m.guid.as_deref().unwrap_or("");
    let header = match (m.is_group, m.chat_name.as_deref()) {
        (true, Some(name)) => format!("[iMessage] group \"{}\" from {} ({})", name, sender, owner),
        (true, None) => format!("[iMessage] group chat from {} ({})", sender, owner),
        _ => format!("[iMessage] DM from {} ({})", sender, owner),
    };
    // What the sender did: a reaction, a message event (edit/unsend), a
    // message with text, or an attachment-only message.
    let what = match &m.reaction {
        Some(r) => {
            let verb = if r.added { "reacted" } else { "removed reaction" };
            match r.target_text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                Some(t) => format!("{header}: {verb} {} to \"{t}\"\n", r.reaction),
                None => format!("{header}: {verb} {} to a message\n", r.reaction),
            }
        }
        None => match &m.event {
            Some(ev) if ev.kind == "edit" => format!(
                "{header}: edited a message to \"{}\"\n",
                m.text.as_deref().unwrap_or("").trim()
            ),
            Some(_) => format!("{header}: unsent a message\n"),
            None => match m.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                Some(t) => format!("{header}: {t}\n"),
                None if !m.attachments.is_empty() => {
                    format!("{header}: sent an attachment\n")
                }
                None => format!("{header}: (no text)\n"),
            },
        },
    };
    let mut s = what;
    if m.is_group {
        s.push_str(&format!("Participants: {}\n", participants));
    }
    // Attachment lines (normal messages): name/type/size so the model knows
    // what was sent even though the bytes ride in the generic webhook payload.
    if m.reaction.is_none() {
        for a in &m.attachments {
            s.push_str(&format!("Attachment: {}\n", attachment_desc(a)));
        }
    }
    match (&m.reaction, &m.event) {
        (Some(r), _) => s.push_str(&format!(
            "Message guid: {guid}\nReacted-to message guid: {} (actions without a target_guid apply to it)",
            r.target_guid
        )),
        (None, Some(ev)) => {
            let verb = if ev.kind == "edit" { "Edited" } else { "Unsent" };
            s.push_str(&format!(
                "Message guid: {guid}\n{verb} message guid: {} (actions without a target_guid apply to it)",
                ev.target_guid
            ))
        }
        (None, None) => s.push_str(&format!("Message guid: {guid}")),
    }
    // Recent conversation (oldest first), minus the triggering message (it's
    // the lines above). Each entry keeps the guid the model should target —
    // for a reaction entry, the reacted-to message rather than the event.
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
            let body = history_body(h);
            let when = fmt_time(h.timestamp);
            let when = if when.is_empty() {
                String::new()
            } else {
                format!("{when} ")
            };
            let target = h
                .reaction
                .as_ref()
                .map(|r| r.target_guid.clone())
                .or_else(|| h.event.as_ref().map(|e| e.target_guid.clone()))
                .unwrap_or_else(|| h.guid.clone());
            format!("[{when}{who}]: {body} (guid: {target})")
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
/// Parse `s` as JSON, tolerating raw control characters inside strings:
/// LLMs frequently emit literal newlines (or tabs) inside `text` values,
/// which strict JSON rejects. On a first-pass failure, escape the raw control
/// characters inside strings (`\n`, `\t`, `\r`, `\uXXXX`) and retry once — so
/// a sloppily-formatted action still parses as an action instead of falling
/// back to sending the raw JSON blob as the message.
fn parse_json_lenient(s: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(s) {
        return Some(v);
    }
    let mut out = String::with_capacity(s.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            // The character after a backslash is part of an escape sequence;
            // pass it through untouched.
            out.push(c);
            escaped = false;
        } else if in_string {
            match c {
                '\\' => {
                    out.push(c);
                    escaped = true;
                }
                '"' => {
                    out.push(c);
                    in_string = false;
                }
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        } else if c == '"' {
            out.push(c);
            in_string = true;
        } else {
            out.push(c);
        }
    }
    serde_json::from_str::<Value>(&out).ok()
}

fn parse_generic_reply(body: Value) -> Option<AgentAction> {
    match body {
        Value::String(s) if !s.trim().is_empty() => Some(AgentAction::Send {
            text: s,
            mentions: vec![],
        }),
        // An action object, an `{"actions": [...]}` wrapper, or a bare array
        // of action objects — all collapse through `parse_actions`.
        Value::Object(_) | Value::Array(_) => actions_to_action(parse_actions(body)?),
        _ => None,
    }
}

/// Accept an OpenAI chat-completions reply: `choices[0].message.content`. The
/// content may be plain text (sent as-is) or JSON — a single action object, a
/// JSON array of action objects, or an `{"actions": [...]}` wrapper (sometimes
/// wrapped in a ```json fence) — try JSON first (leniently: raw newlines inside
/// strings are repaired), fall back to plain text.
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
    if let Some(v) = parse_json_lenient(candidate) {
        if let Some(actions) = parse_actions(v) {
            if let Some(action) = actions_to_action(actions) {
                return Some(action);
            }
        }
    }
    Some(AgentAction::Send {
        text: trimmed.to_string(),
        mentions: vec![],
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
    // Optional @mentions: an array of {text, address} objects (see
    // `parse_mention`); absent or malformed entries degrade to a plain
    // message rather than failing the action.
    let mentions = || {
        obj.get("mentions")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(parse_mention).collect())
            .unwrap_or_default()
    };
    let action = obj
        .get("action")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();

    match action.as_str() {
        "" | "send" | "message" | "say" | "text" => {
            let text = text()?;
            Some(AgentAction::Send {
                text,
                mentions: mentions(),
            })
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
                mentions: mentions(),
                target_guid: target(),
            })
        }
        "edit" | "modify" | "amend" => match text() {
            Some(text) => Some(AgentAction::Edit {
                text,
                mentions: mentions(),
                target_guid: target(),
            }),
            None => {
                log::warn!("edit action with no text: {obj:?}");
                None
            }
        },
        "unsend" | "delete" | "recall" | "remove_message" => {
            Some(AgentAction::Unsend {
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
                .or_else(|| obj.get("choices"))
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
        "vcard" | "send_vcard" | "contact" | "business_card" | "share_contact" => {
            Some(AgentAction::VCard)
        }
        other => {
            // Unknown action: fall back to a plain send when text is present,
            // otherwise treat it as "stay silent".
            log::warn!("unknown agent action '{other}'; falling back to send/none");
            text().map(|text| AgentAction::Send {
                text,
                mentions: mentions(),
            })
        }
    }
}

/// Parse one @mention entry from a `mentions` array: `{text|name,
/// address|email|handle}` — both fields required; malformed entries are
/// skipped (a sloppy mention list degrades to plain text, not a failed
/// action).
fn parse_mention(v: &Value) -> Option<Mention> {
    let obj = v.as_object()?;
    let text = obj
        .get("text")
        .or_else(|| obj.get("name"))
        .and_then(|v| v.as_str())?
        .trim();
    let address = obj
        .get("address")
        .or_else(|| obj.get("email"))
        .or_else(|| obj.get("handle"))
        .and_then(|v| v.as_str())?
        .trim();
    if text.is_empty() || address.is_empty() {
        return None;
    }
    Some(Mention {
        text: text.to_string(),
        address: address.to_string(),
    })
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
            attachments: Vec::new(),
            reaction: None,
            event: None,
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
                attachments: vec![],
                reaction: None,
                event: None,
            },
            crate::transport::HistoryMessage {
                sender: Some("alice@example.com".into()),
                text: Some("second thing".into()),
                guid: "GUID-2".into(),
                timestamp: None,
                is_from_me: false,
                attachments: vec![],
                reaction: None,
                event: None,
            },
            // The bot's own send (an echo), and the triggering message itself
            // (must not be duplicated in the context block).
            crate::transport::HistoryMessage {
                sender: None,
                text: Some("bot reply".into()),
                guid: "GUID-BOT".into(),
                timestamp: None,
                is_from_me: true,
                attachments: vec![],
                reaction: None,
                event: None,
            },
            crate::transport::HistoryMessage {
                sender: Some("alice@example.com".into()),
                text: Some("hey bot".into()),
                guid: "GUID-NOW".into(),
                timestamp: None,
                is_from_me: false,
                attachments: vec![],
                reaction: None,
                event: None,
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

    /// A reply whose JSON carries a literal newline inside `text` (the classic
    /// LLM quirk) still parses — the raw newline becomes a paragraph break
    /// instead of the whole blob being sent as the message.
    #[test]
    fn parse_openai_reply_repairs_raw_newlines_in_json() {
        let content = "{\"action\":\"send\",\"text\":\"step 1: find something alive.\nhonestly the boring half\"}";
        let body = serde_json::json!({
            "choices": [{
                "message": {
                    "content": content
                }
            }]
        });
        assert_eq!(
            parse_openai_reply(body),
            Some(AgentAction::Send {
                text: "step 1: find something alive.\nhonestly the boring half".into(),
                mentions: vec![]
            })
        );
    }

    /// `parse_json_lenient` leaves valid JSON untouched, repairs raw control
    /// characters inside strings, and does not disturb escape sequences.
    #[test]
    fn parse_json_lenient_escapes_raw_control_chars() {
        // Valid JSON: unchanged.
        assert_eq!(
            parse_json_lenient(r#"{"action":"send","text":"hi"}"#),
            Some(serde_json::json!({"action": "send", "text": "hi"}))
        );
        // Raw newline + tab inside a string: repaired.
        let raw = "{\n  \"text\": \"a\nb\tc\"\n}";
        assert_eq!(
            parse_json_lenient(raw),
            Some(serde_json::json!({"text": "a\nb\tc"}))
        );
        // An escaped quote does not end the string, so a later raw newline is
        // still repaired.
        let escaped_quote = "{\"text\": \"say \\\"hi\\\"\nbye\"}";
        assert_eq!(
            parse_json_lenient(escaped_quote),
            Some(serde_json::json!({"text": "say \"hi\"\nbye"}))
        );
        // Garbage stays garbage.
        assert_eq!(parse_json_lenient("not json at all"), None);
    }

    /// The vcard action parses from its aliases, carrying no fields.
    #[test]
    fn vcard_action_parses_from_aliases() {
        for name in ["vcard", "send_vcard", "contact", "business_card", "share_contact"] {
            let body = serde_json::json!({"action": name});
            assert_eq!(
                parse_action(body),
                Some(AgentAction::VCard),
                "alias {name} should parse as the vcard action"
            );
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
                text: "hi".into(),
                mentions: vec![]
            }),
            "a one-element action list collapses to the plain action"
        );
        // A single object (the legacy shape) is unchanged.
        let single = serde_json::json!({"action": "send", "text": "hello"});
        assert_eq!(
            actions_to_action(parse_actions(single).unwrap()),
            Some(AgentAction::Send {
                text: "hello".into(),
                mentions: vec![]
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
                    text: "one".into(),
                    mentions: vec![]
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
                text: "just words".into(),
                mentions: vec![]
            })
        );
    }

    /// The generic webhook path accepts the same action shapes: a top-level
    /// array of action objects (which the docs promise) collapses into a
    /// Multi, and a single action object works as before.
    #[test]
    fn generic_reply_accepts_top_level_action_array() {
        let body = serde_json::json!([
            {"action": "react", "reaction": "love", "target_guid": "G1"},
            {"action": "send", "text": "and this"}
        ]);
        match parse_generic_reply(body) {
            Some(AgentAction::Multi(actions)) => {
                assert_eq!(actions.len(), 2);
                assert_eq!(
                    actions[0],
                    AgentAction::React {
                        reaction: "love".into(),
                        target_guid: Some("G1".into())
                    }
                );
            }
            other => panic!("expected Multi, got {other:?}"),
        }
        // A single action object on the generic path is unchanged.
        assert_eq!(
            parse_generic_reply(serde_json::json!({"action": "unsend", "target_guid": "G2"})),
            Some(AgentAction::Unsend {
                target_guid: Some("G2".into())
            })
        );
    }

    /// @mentions parse from a `mentions` array on send / reply / edit: each
    /// entry carries the literal substring to highlight and the person's
    /// address. Malformed entries are skipped, not fatal.
    #[test]
    fn mention_actions_parse_with_mentions() {
        let body = serde_json::json!({
            "action": "send",
            "text": "hey @John and @bob, thoughts?",
            "mentions": [
                {"text": "@John", "address": "john@example.com"},
                {"text": "@bob", "address": "bob@example.com"},
                {"text": "@nobody"},              // no address -> skipped
                "just a string"                    // not an object -> skipped
            ]
        });
        assert_eq!(
            parse_action(body),
            Some(AgentAction::Send {
                text: "hey @John and @bob, thoughts?".into(),
                mentions: vec![
                    Mention {
                        text: "@John".into(),
                        address: "john@example.com".into()
                    },
                    Mention {
                        text: "@bob".into(),
                        address: "bob@example.com".into()
                    },
                ],
            })
        );
        // Alias keys (name / email) parse the same.
        let body = serde_json::json!({
            "action": "reply",
            "text": "@Jane look",
            "mentions": [{"name": "@Jane", "email": "jane@example.com"}]
        });
        match parse_action(body) {
            Some(AgentAction::Reply { text, mentions, .. }) => {
                assert_eq!(text, "@Jane look");
                assert_eq!(mentions.len(), 1);
                assert_eq!(mentions[0].address, "jane@example.com");
            }
            other => panic!("expected a Reply action, got {other:?}"),
        }
        // No mentions key -> an empty list (plain message).
        let body = serde_json::json!({"action": "send", "text": "plain"});
        assert_eq!(
            parse_action(body),
            Some(AgentAction::Send {
                text: "plain".into(),
                mentions: vec![]
            })
        );
    }

    /// The edit / unsend actions parse with their aliases; edit requires
    /// text (the new content), unsend does not.
    #[test]
    fn edit_and_unsend_actions_parse() {
        // Edit with an explicit target.
        let body = serde_json::json!({
            "action": "edit",
            "text": "corrected wording",
            "target_guid": "MSG-GUID"
        });
        assert_eq!(
            parse_action(body),
            Some(AgentAction::Edit {
                text: "corrected wording".into(),
                mentions: vec![],
                target_guid: Some("MSG-GUID".into()),
            })
        );
        // Edit aliases.
        for name in ["edit", "modify", "amend"] {
            let body = serde_json::json!({"action": name, "text": "x"});
            assert!(
                matches!(parse_action(body), Some(AgentAction::Edit { .. })),
                "alias {name} should parse as the edit action"
            );
        }
        // Edit without text is skipped (no content to edit it to).
        let body = serde_json::json!({"action": "edit"});
        assert_eq!(parse_action(body), None);
        // Unsend with and without a target.
        let body = serde_json::json!({"action": "unsend", "target_guid": "MSG-GUID"});
        assert_eq!(
            parse_action(body),
            Some(AgentAction::Unsend {
                target_guid: Some("MSG-GUID".into())
            })
        );
        for name in ["unsend", "delete", "recall", "remove_message"] {
            let body = serde_json::json!({"action": name});
            assert_eq!(
                parse_action(body),
                Some(AgentAction::Unsend { target_guid: None }),
                "alias {name} should parse as the unsend action"
            );
        }
    }

    /// Message events (edit / unsend) reach the webhook payload as `event`,
    /// and the OpenAI prompt says what happened and to which message.
    #[test]
    fn event_triggers_reach_payload_and_prompt() {
        // Generic payload: an unsend trigger carries the event.
        let mut m = inbound("EVENT-ENV");
        m.text = None;
        m.event = Some(crate::transport::MessageEventInfo {
            kind: "unsend".into(),
            target_guid: "TARGET-GUID".into(),
        });
        let p = generic_payload(&m, "");
        assert_eq!(p["event"]["kind"], "unsend");
        assert_eq!(p["event"]["target_guid"], "TARGET-GUID");
        assert!(p["text"].is_null());

        // OpenAI prompt: the unsend line + the target guid line.
        let pr = openai_prompt(&m);
        assert!(pr.contains("unsent a message"), "{pr}");
        assert!(
            pr.contains("Unsent message guid: TARGET-GUID"),
            "{pr}"
        );

        // An edit trigger: text carries the new content, prompt says so.
        let mut m = inbound("EVENT-ENV2");
        m.text = Some("the new wording".into());
        m.event = Some(crate::transport::MessageEventInfo {
            kind: "edit".into(),
            target_guid: "TARGET-GUID2".into(),
        });
        let pr = openai_prompt(&m);
        assert!(
            pr.contains("edited a message to \"the new wording\""),
            "{pr}"
        );
        assert!(
            pr.contains("Edited message guid: TARGET-GUID2"),
            "{pr}"
        );
    }

    /// The generic webhook payload carries reactions and attachments: a
    /// tapback trigger has `reaction` set (text null), a picture trigger has
    /// `attachments` with metadata (+ base64 bytes for images).
    #[test]
    fn generic_payload_carries_reaction_and_attachments() {
        let mut m = inbound("EVENT-GUID");
        m.text = None;
        m.reaction = Some(crate::transport::ReactionInfo {
            reaction: "love".into(),
            added: true,
            target_guid: "TARGET-GUID".into(),
            target_text: Some("the message".into()),
        });
        let p = generic_payload(&m, "");
        assert_eq!(p["text"], Value::Null);
        assert_eq!(p["reaction"]["reaction"], "love");
        assert_eq!(p["reaction"]["target_guid"], "TARGET-GUID");
        assert_eq!(p["reaction"]["added"], true);
        assert_eq!(p["attachments"], serde_json::json!([]));

        // A picture message: metadata + inlined bytes.
        let mut m = inbound("PIC-GUID");
        m.attachments = vec![AttachmentInfo {
            mime: "image/jpeg".into(),
            uti: "public.jpeg".into(),
            name: Some("photo.jpg".into()),
            size: 240_000,
            data_base64: Some("aGVsbG8=".into()),
        }];
        let p = generic_payload(&m, "");
        assert!(p["reaction"].is_null());
        assert_eq!(p["attachments"][0]["mime"], "image/jpeg");
        assert_eq!(p["attachments"][0]["name"], "photo.jpg");
        assert_eq!(p["attachments"][0]["data_base64"], "aGVsbG8=");
    }

    /// The OpenAI payload inlines attachment bytes: an image attachment
    /// becomes an `image_url` data-URL part, an audio attachment an
    /// `input_audio` part, with the text prompt leading as a `text` part.
    /// Attachments without bytes (or non-media ones) contribute no part —
    /// they're described in the text prompt only — and with nothing inline
    /// the content stays a plain string (text-only endpoints stay happy).
    #[test]
    fn openai_payload_inlines_image_and_audio_parts() {
        let mut m = inbound("PIC-GUID");
        m.text = None;
        m.attachments = vec![
            AttachmentInfo {
                mime: "image/heic".into(),
                uti: "public.image".into(),
                name: Some("IMG_4730.HEIC".into()),
                size: 58_000,
                data_base64: Some("aGVsbG8=".into()),
            },
            AttachmentInfo {
                mime: "audio/x-m4a".into(),
                uti: "com.apple.coreaudio-format".into(),
                name: None,
                size: 45_000,
                data_base64: Some("d293Ym94".into()),
            },
            AttachmentInfo {
                mime: "application/pdf".into(),
                uti: "com.adobe.pdf".into(),
                name: Some("doc.pdf".into()),
                size: 12_000,
                data_base64: None,
            },
        ];
        let p = openai_payload(&m, "test-model", "");
        assert_eq!(p["model"], "test-model");
        let content = &p["messages"][1]["content"];
        let parts = content
            .as_array()
            .expect("multimodal content must be an array");
        assert_eq!(parts[0]["type"], "text");
        assert!(
            parts[0]["text"].as_str().unwrap().contains("IMG_4730.HEIC"),
            "text part must carry the prompt: {:?}",
            parts[0]
        );
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(
            parts[1]["image_url"]["url"],
            "data:image/heic;base64,aGVsbG8="
        );
        assert_eq!(parts[2]["type"], "input_audio");
        assert_eq!(parts[2]["input_audio"]["format"], "m4a");
        assert_eq!(parts[2]["input_audio"]["data"], "d293Ym94");

        // Nothing inline → the plain-string content shape.
        let mut m2 = inbound("TEXT-GUID");
        m2.attachments = vec![];
        let p2 = openai_payload(&m2, "", "");
        assert!(p2["messages"][1]["content"].is_string());
        assert!(p2.get("model").is_none(), "empty model must be omitted");
    }

    /// The `extra_context` knob reaches the model on every call: for the
    /// openai provider it is appended to the system message after the action
    /// contract; for the generic provider it rides as a top-level field.
    #[test]
    fn extra_context_reaches_every_call() {
        let p = openai_payload(&inbound("CTX-1"), "m", "Always sign replies with a 🍎");
        let system = p["messages"][0]["content"].as_str().unwrap();
        assert!(
            system.contains("Always sign replies with a 🍎"),
            "system message must carry the standing instructions"
        );
        // The action contract is still there too.
        assert!(system.contains(openai_system()));

        let g = generic_payload(&inbound("CTX-2"), "keep it terse");
        assert_eq!(g["extra_context"], "keep it terse");
        // Unset: the field is present but empty (stable payload shape).
        let g2 = generic_payload(&inbound("CTX-3"), "");
        assert_eq!(g2["extra_context"], "");
    }

    /// The OpenAI prompt renders a reaction trigger (what was reacted to +
    /// both guids) and describes attachments by name/type/size, so a
    /// text-only model can still acknowledge what was sent.
    #[test]
    fn openai_prompt_renders_reactions_and_attachments() {
        // Reaction trigger.
        let mut m = inbound("EVENT-GUID");
        m.text = None;
        m.reaction = Some(crate::transport::ReactionInfo {
            reaction: "love".into(),
            added: true,
            target_guid: "TARGET-GUID".into(),
            target_text: Some("the message".into()),
        });
        let p = openai_prompt(&m);
        assert!(p.contains("reacted love to \"the message\""), "{p}");
        assert!(p.contains("Message guid: EVENT-GUID"), "{p}");
        assert!(
            p.contains("Reacted-to message guid: TARGET-GUID"),
            "{p}"
        );

        // Attachment-only message.
        let mut m = inbound("PIC-GUID");
        m.text = None;
        m.attachments = vec![AttachmentInfo {
            mime: "image/jpeg".into(),
            uti: "public.jpeg".into(),
            name: Some("photo.jpg".into()),
            size: 240_000,
            data_base64: None,
        }];
        let p = openai_prompt(&m);
        assert!(p.contains("sent an attachment"), "{p}");
        assert!(
            p.contains("Attachment: photo.jpg (image/jpeg, 234 KB)"),
            "{p}"
        );

        // History entries: a reaction entry's target guid is the reacted-to
        // message (what the model would act on), an attachment entry describes
        // what was sent.
        let mut m = inbound("TRIGGER");
        m.history = vec![
            HistoryMessage {
                sender: Some("alice@example.com".into()),
                text: None,
                guid: "RX-GUID".into(),
                timestamp: None,
                is_from_me: false,
                attachments: vec![],
                reaction: Some(crate::transport::ReactionInfo {
                    reaction: "like".into(),
                    added: true,
                    target_guid: "H-TARGET".into(),
                    target_text: Some("hi there".into()),
                }),
                event: None,
            },
            HistoryMessage {
                sender: Some("bob@example.com".into()),
                text: None,
                guid: "PIC2-GUID".into(),
                timestamp: None,
                is_from_me: false,
                attachments: vec![AttachmentInfo {
                    mime: "audio/mp4".into(),
                    uti: "com.apple.coreaudio-format".into(),
                    name: None,
                    size: 45_000,
                    data_base64: None,
                }],
                reaction: None,
                event: None,
            },
        ];
        let p = openai_prompt(&m);
        assert!(
            p.contains("reacted like to \"hi there\" (guid: H-TARGET)"),
            "{p}"
        );
        assert!(
            p.contains("sent voice message (audio/mp4, 43 KB) (guid: PIC2-GUID)"),
            "{p}"
        );
    }

    /// Size formatting for attachment descriptions.
    #[test]
    fn fmt_size_reads_naturally() {
        assert_eq!(fmt_size(512), "512 B");
        assert_eq!(fmt_size(240 * 1024), "240 KB");
        assert_eq!(fmt_size(1_572_864), "1.5 MB");
    }
}
