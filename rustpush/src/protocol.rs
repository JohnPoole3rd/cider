//! The JSON-lines-over-stdio protocol between `bridge.py` and this sidecar.
//!
//! Wire contract (one JSON object per line, both directions):
//!
//!   request   {"jsonrpc":"2.0","id":<int>,"method":<str>,"params"?:{...}}
//!   response  {"id":<int>,"result":{...}}          // or {"id":<int>,"error":{"code","message"}}
//!   notify    {"method":<str>,"params":{...}}      // no "id"
//!
//! Methods the bridge calls: `initialize`, `status`, `chats.list`,
//! `watch.subscribe`, `send`. Notifications the bridge consumes: `message`,
//! `watch.overflow`. This module owns the wire types + the serve loop; the actual
//! iMessage logic lives in the [`Handler`] impl (transport.rs).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;

/// Errors surfaced to the bridge as `{"error":{"code","message"}}`. Codes are
/// stable integers so the bridge (and humans reading logs) can branch on them.
#[derive(Debug, Clone)]
pub struct SidecarError {
    pub code: i32,
    pub message: String,
}

impl SidecarError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(1, message)
    }
}

impl From<anyhow::Error> for SidecarError {
    fn from(e: anyhow::Error) -> Self {
        Self::internal(format!("{:#}", e))
    }
}

// --------------------------------------------------------------------- wire types

#[derive(Debug, Deserialize)]
pub struct Request {
    /// Echoed back verbatim in the response. The bridge uses incrementing ints,
    /// but we keep it generic so any JSON id round-trips.
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct Response {
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

#[derive(Debug, Serialize)]
pub struct ErrorBody {
    pub code: i32,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct Notification {
    pub method: String,
    pub params: Value,
}

/// An inbound iMessage, shaped exactly as `bridge.py` consumes it (see
/// `AgentClient.reply` + `_handle_message`). The transport builds these from
/// rustpush's `MessageInst`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboundMessage {
    /// Stable integer chat id assigned by the sidecar's chat registry. The bridge
    /// passes it back on `send`, and filters on it via `chat_filter`.
    pub chat_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_identifier: Option<String>,
    pub is_group: bool,
    /// The sender's handle (email or phone). The bridge reads `sender` (falls back
    /// to `handle`) to populate the webhook's `from`.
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

/// A chat entry for `chats.list` (lets you copy a group's `chat_id` into config).
#[derive(Debug, Clone, Serialize)]
pub struct ChatInfo {
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_identifier: Option<String>,
    pub is_group: bool,
}

// --------------------------------------------------------------------- handler

/// The iMessage side of the sidecar. Implemented by `transport::ImessageTransport`.
/// Default methods cover the "nothing special to do" cases so the transport only
/// overrides what it actually needs.
#[async_trait::async_trait]
pub trait Handler: Send + Sync {
    /// Readiness probe. The bridge calls this first; return once signed in + subscribed.
    async fn initialize(&self) -> Result<Value, SidecarError>;

    /// Optional status snapshot (the bridge treats failure as non-fatal).
    async fn status(&self) -> Result<Value, SidecarError> {
        Ok(json!({"ready": true}))
    }

    /// List known chats for discovery / config.
    async fn chats_list(&self, _params: &Value) -> Result<Value, SidecarError> {
        Ok(json!({"chats": []}))
    }

    /// Start (or re-start) the inbound stream. `params.since_rowid` is an optional
    /// resume cursor after a `watch.overflow`.
    async fn watch_subscribe(&self, _params: &Value) -> Result<Value, SidecarError> {
        Ok(json!({"subscribed": true}))
    }

    /// Deliver a reply. `params` = `{"chat_id": <int>, "text": <str>}`.
    async fn send(&self, params: &Value) -> Result<Value, SidecarError>;
}

// --------------------------------------------------------------------- serve loop

/// A serialized JSON-lines writer over stdout. Shared (Arc) so both the request
/// dispatcher and the message pump can emit without interleaving partial lines.
pub struct Writer {
    inner: tokio::sync::Mutex<tokio::io::Stdout>,
}

impl Writer {
    pub fn new() -> Self {
        Self { inner: tokio::sync::Mutex::new(tokio::io::stdout()) }
    }

    pub async fn emit(&self, value: &Value) {
        if let Ok(line) = serde_json::to_string(value) {
            use tokio::io::AsyncWriteExt;
            let mut out = self.inner.lock().await;
            let _ = out.write_all(line.as_bytes()).await;
            let _ = out.write_all(b"\n").await;
            let _ = out.flush().await;
        }
    }
}

/// Run the protocol server: pump inbound `messages` out as notifications while
/// dispatching stdin requests to `handler`. Returns when stdin closes (the bridge
/// went away) — at which point the bridge's reconnect loop respawns us.
pub async fn serve<H: Handler>(
    handler: Arc<H>,
    mut messages: mpsc::Receiver<InboundMessage>,
) -> anyhow::Result<()> {
    let writer = Arc::new(Writer::new());

    // Message pump: transport -> stdout notifications.
    let pump_writer = writer.clone();
    tokio::spawn(async move {
        while let Some(m) = messages.recv().await {
            let note = Notification {
                method: "message".into(),
                params: json!({ "message": m }),
            };
            pump_writer.emit(&serde_json::to_value(&note).unwrap_or_default()).await;
        }
    });

    // Request loop: stdin -> handler -> stdout responses.
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            break; // EOF: bridge closed stdin
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(line) {
            Ok(req) => handle_request(&*handler, req).await,
            Err(e) => Response {
                id: Value::Null,
                result: None,
                error: Some(ErrorBody {
                    code: -32700, // JSON-RPC parse error
                    message: format!("parse error: {e}"),
                }),
            },
        };
        writer.emit(&serde_json::to_value(&resp).unwrap_or_default()).await;
    }

    Ok(())
}

/// Route one request to the handler and build the response.
async fn handle_request<H: Handler + ?Sized>(handler: &H, req: Request) -> Response {
    let result = match req.method.as_str() {
        "initialize" => handler.initialize().await,
        "status" => handler.status().await,
        "chats.list" => handler.chats_list(&req.params).await,
        "watch.subscribe" => handler.watch_subscribe(&req.params).await,
        "send" => handler.send(&req.params).await,
        other => Err(SidecarError::new(
            -32601,
            format!("method not found: {other}"),
        )),
    };
    match result {
        Ok(value) => Response {
            id: req.id,
            result: Some(value),
            error: None,
        },
        Err(e) => Response {
            id: req.id,
            result: None,
            error: Some(ErrorBody { code: e.code, message: e.message }),
        },
    }
}