//! Sidecar runtime configuration — everything is env-driven with sensible
//! defaults, so a bare `rustpush-bridge run` just works next to
//! `hardware-identity.json`. The `init` subcommand creates that identity file.
//!
//! Apple credentials are deliberately *not* read from env — they are typed at the
//! TTY during the one-time interactive sign-in (see `transport.rs`).

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;

use anyhow::Result;

/// Runtime settings, all from the environment. Every field has a working default,
/// so the daemon runs even with no env set (you just won't forward until you set
/// `IMESSAGE_AGENT_WEBHOOK_URL`).
#[derive(Debug, Clone)]
pub struct SidecarConfig {
    // -- device / transport ---------------------------------------------------
    /// Path to the fabricated hardware identity JSON (made by `init`).
    pub hw_identity: PathBuf,
    /// anisette-v3 endpoint used to derive anisette data from the identity.
    pub anisette_url: String,
    /// Where tokens / IDS identity / activation state are persisted between runs.
    pub state_dir: PathBuf,
    /// Display name Apple shows for this device (Messages "this device").
    pub device_name: String,

    // -- agent webhook --------------------------------------------------------
    /// The agent's webhook URL. Each inbound message is POSTed here; the JSON
    /// reply (`{"text": ...}` / `{"reply": ...}` / `{"message": ...}` / a bare
    /// string) is sent back over iMessage. Empty = receive but don't forward.
    pub agent_webhook_url: String,
    /// Extra headers added to the webhook POST (e.g. an auth token).
    pub agent_webhook_headers: HashMap<String, String>,
    /// How long to wait for the agent to reply before giving up on that message.
    pub agent_timeout_s: u64,

    // -- filtering ------------------------------------------------------------
    /// Empty = bridge every chat; otherwise only these integer chat ids.
    pub chat_filter: Vec<i64>,
    /// Only reply inside group chats (skip 1:1 DMs).
    pub group_only: bool,
    /// Don't react to the bot's own outgoing messages.
    pub skip_from_me: bool,

    // -- resilience -----------------------------------------------------------
    /// Seconds to wait before retrying a failed sign-in / registration.
    pub reconnect_delay_s: u64,
}

impl SidecarConfig {
    /// Build from the environment. Every field has a working default.
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            hw_identity: env_path("IMESSAGE_HW_IDENTITY", "hardware-identity.json"),
            anisette_url: env::var("IMESSAGE_ANISETTE_URL").unwrap_or_else(|_| {
                // SideStore's public anisette-v3 server; self-host and override if
                // you'd rather not depend on a third party. iMessage *content* is
                // never routed through it — only anisette provisioning material.
                "https://ani.sidestore.io".to_string()
            }),
            state_dir: env::var("IMESSAGE_STATE_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| {
                    env::var("HOME")
                        .map(|h| PathBuf::from(h).join(".local/share/rustpush-bridge"))
                        .unwrap_or_else(|_| PathBuf::from("./state"))
                }),
            device_name: env::var("IMESSAGE_DEVICE_NAME")
                .unwrap_or_else(|_| "iMessage Bridge".to_string()),

            agent_webhook_url: env::var("IMESSAGE_AGENT_WEBHOOK_URL").unwrap_or_default(),
            agent_webhook_headers: env::var("IMESSAGE_AGENT_WEBHOOK_HEADERS")
                .ok()
                .and_then(|v| serde_json::from_str(&v).ok())
                .unwrap_or_default(),
            agent_timeout_s: env_u64("IMESSAGE_AGENT_TIMEOUT_S", 60),

            chat_filter: env::var("IMESSAGE_CHAT_FILTER")
                .ok()
                .map(|v| {
                    v.split(',')
                        .filter_map(|s| s.trim().parse::<i64>().ok())
                        .collect()
                })
                .unwrap_or_default(),
            group_only: env_bool("IMESSAGE_GROUP_ONLY", true),
            skip_from_me: env_bool("IMESSAGE_SKIP_FROM_ME", true),

            reconnect_delay_s: env_u64("IMESSAGE_RECONNECT_DELAY_S", 5),
        })
    }
}

// ------------------------------------------------------------------ env helpers

fn env_path(key: &str, default: &str) -> PathBuf {
    env::var(key).map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(default))
}

fn env_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn env_bool(key: &str, default: bool) -> bool {
    match env::var(key) {
        Ok(v) => matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        Err(_) => default,
    }
}