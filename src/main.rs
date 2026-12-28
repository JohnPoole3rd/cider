//! cider — a Linux-native iMessage bridge, fully in Rust.
//!
//! One binary, two commands:
//!
//!   * `init`  — (optional) fabricate a hardware identity JSON and exit; `run`
//!              fabricates and persists one automatically if none exists.
//!   * `run`   — (default) sign into Apple, register the device, then forward
//!              every inbound group message to an AI agent webhook and send the
//!              agent's reply back over iMessage.
//!
//!   config.rs    — runtime settings (config.yaml + env overrides)
//!   identity.rs  — the fabricated hardware identity + its generator
//!   keystore.rs  — persistent plist-backed keystore for rustpush device keys
//!   os_config.rs — "what device am I?": the OSConfig impl built from that identity
//!   transport.rs — sign-in, device registration, inbound pump, outbound send
//!   agent.rs     — the webhook client (POST inbound -> agent, reply -> iMessage)
//!   engagement.rs — when to talk: wake word / reply / DM + conversation window
//!   security.rs  — who may talk: owner + allowed-sender resolution
//!   dedup.rs     — cross-restart seen-guid memory, so registration replays
//!                  don't make the bot re-reply to the whole backlog
//!   forward.rs   — ordered dispatch: per-chat queues keep a burst answered in arrival order
//!
//! The first `run` is interactive (Apple ID + password + 2FA at /dev/tty); later
//! runs reload persisted state from the config's `device.state_dir` and
//! re-register.

mod agent;
mod config;
mod dedup;
mod engagement;
mod forward;
mod identity;
mod keystore;
mod os_config;
mod security;
mod transport;
mod vcard;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tokio::sync::mpsc;

use agent::AgentClient;
use config::SidecarConfig;
use engagement::{Engagement, EngagementGate};
use forward::{Forwarder, TransportSink};
use identity::HardwareIdentity;
use os_config::MacBotConfig;
use security::AccessPolicy;
use transport::{ImessageTransport, InboundMessage};

#[derive(Parser)]
#[command(
    name = "cider",
    version,
    about = "Linux-native iMessage bridge: signs into Apple, forwards group-chat messages to an AI agent webhook"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Fabricate a hardware identity JSON and exit (no sign-in)
    Init {
        /// Mac model identifier (e.g. MacBookPro16,1); random if omitted
        #[arg(long)]
        model: Option<String>,
        /// Seed for a reproducible identity (int or string)
        #[arg(long)]
        seed: Option<String>,
        /// Write the JSON here (default: <state_dir>/hardware-identity.json)
        #[arg(long, short)]
        out: Option<PathBuf>,
        /// Print the known model table and exit
        #[arg(long)]
        list_models: bool,
    },
    /// Run the bridge: sign in, receive messages, forward to the agent webhook
    /// (this is the default when no subcommand is given)
    Run,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Logs go to stderr; the agent webhook is the only outbound channel.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stderr)
        .init();

    match Cli::parse().command {
        Some(Command::Init { model, seed, out, list_models }) => {
            cmd_init(model, seed, out, list_models)
        }
        // No subcommand given -> run (the daemon).
        Some(Command::Run) | None => cmd_run().await,
    }
}

/// `init`: fabricate a hardware identity, print a summary, write the JSON.
fn cmd_init(
    model: Option<String>,
    seed: Option<String>,
    out: Option<PathBuf>,
    list_models: bool,
) -> Result<()> {
    if list_models {
        println!("{:<18} {:<6} Board ID / description", "Model identifier", "Year");
        for (m, board, year, desc) in identity::INTEL_MODELS {
            println!("{m:<18} {year:<6} {board}  ({desc})");
        }
        return Ok(());
    }

    let id = HardwareIdentity::generate(model.as_deref(), seed.as_deref());
    // Default: the state dir's identity file — where `cider run` looks for
    // it (and fabricates one automatically if missing).
    let cfg = SidecarConfig::load()?;
    let path = out.unwrap_or_else(|| cfg.device.state_dir.join("hardware-identity.json"));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    id.to_json_file(&path)?;

    println!("Fabricated Apple hardware identity");
    println!("  Model (product_type) : {}  ({})", id.product_type, id.model_description);
    println!("  Board ID             : {}", id.board_id);
    println!("  Serial               : {}   (12-char, new format)", id.serial);
    println!("  MLB                  : {}  (17-char, new format)", id.mlb);
    println!("  UDID                 : {}", id.udid);
    println!("  MAC (ROM)            : {}   (rom: {})", id.mac, id.mac_rom);
    println!();
    println!("Reuse this set across sign-ins; don't regenerate between them.");
    println!("`cider run` reuses this file automatically — no init step required.");
    println!("Wrote JSON -> {}", path.display());
    Ok(())
}

/// Seconds to wait before retrying a failed sign-in/registration. The retry
/// loop is infinite and this only paces transient failures, so it's a fixed
/// value rather than a config knob.
const SIGNIN_RETRY_DELAY_S: u64 = 5;

/// `run`: the daemon — sign in + register (background, retrying), then forward
/// inbound messages to the agent webhook and send the replies back.
async fn cmd_run() -> Result<()> {
    // Pin rustls's process-level crypto provider *before* any TLS config is
    // built (APNs, IDS, QUIC). The graph enables both `ring` and
    // `aws-lc-rs`, so rustls 0.23 can't choose automatically and panics at the
    // first ClientConfig::builder(). `aws_lc_rs` is the non-deprecated
    // provider and offers post-quantum hybrid key exchange (X25519MLKEM768 by
    // default) — ring's `default_provider()` is deprecated precisely because
    // it lacks PQ support. aws-lc-rs is already in the graph (the vendored
    // rustls_psk fork defaults to it), so this adds no new build deps; PQ is
    // opportunistic in TLS 1.3 and falls back to X25519 with servers that
    // don't advertise it. Idempotent: ignoring a second install is fine
    // (OnceLock semantics).
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    // Config: config.yaml (if present) then env overrides on top.
    let cfg = SidecarConfig::load()?;
    // Install the persistent keystore *before* any rustpush key operation
    // (sign-in, IDS identity, APS activation) — rustpush panics with
    // "GLOBAL not initialized" otherwise.
    keystore::init(&cfg.device.state_dir)?;
    // The hardware identity lives in the state dir and is fabricated on
    // first run if absent — nothing for the user to create or point at.
    let identity_path = cfg.device.state_dir.join("hardware-identity.json");
    let identity = if identity_path.exists() {
        HardwareIdentity::load(&identity_path)?
    } else {
        let id = HardwareIdentity::generate(None, None);
        id.to_json_file(&identity_path)?;
        log::info!(
            "fabricated a new hardware identity ({}) at {}",
            id.product_type,
            identity_path.display()
        );
        id
    };
    let os_config = MacBotConfig::new(identity, cfg.device.name.clone());

    // Wire the transport: an mpsc channel carries inbound messages from the
    // rustpush pump to the forwarder below.
    let (tx, mut rx) = mpsc::channel(256);
    let transport = Arc::new(ImessageTransport::new(cfg.clone(), os_config, tx));
    let agent = Arc::new(AgentClient::new(
        cfg.agent.webhook_url.clone(),
        cfg.agent.webhook_headers.clone(),
        cfg.agent.timeout_s,
        cfg.agent.provider.clone(),
        cfg.agent.model.clone(),
        cfg.agent.extra_context.clone(),
        cfg.tools.clone(),
    ));

    if !agent.enabled() {
        log::warn!(
            "agent.webhook_url is empty; messages will be received but not forwarded"
        );
    }

    // Connector: sign-in + registration run in the *background*, retrying on
    // failure so a transient network error doesn't kill the daemon. The forwarder
    // below simply waits on the channel until the pump starts delivering.
    {
        let t = transport.clone();
        let delay = SIGNIN_RETRY_DELAY_S;
        tokio::spawn(async move {
            loop {
                match t.connect().await {
                    Ok(()) => {
                        log::info!("signed in + registered; listening for messages");
                        break;
                    }
                    Err(e) => {
                        log::error!("sign-in failed: {e:#}; retrying in {delay}s");
                        tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                    }
                }
            }
        });
    }

    // Forwarder: consume inbound messages, apply the filters + security +
    // engagement gates, ask the agent, and perform the action it chose
    // (send / quoted reply / react / member change / vcard / silence). Each
    // chat is handled by its own worker task, so a slow agent in one chat
    // can't block the stream or other chats.
    //
    // Dedup by message guid, persisted across restarts (state dir): APNs can
    // redeliver the same push (e.g. after a reconnect), and re-registration
    // re-delivers chat history — without memory the bot would re-reply to the
    // whole backlog on every restart.
    let mut seen = dedup::SeenStore::persistent(cfg.device.state_dir.join("seen-guids.json"));
    // The engagement gate decides WHEN the bot talks (wake word / reply /
    // DM + conversation window). Shared with the reply tasks so the bot's
    // own sends keep the conversation window open.
    let gate = Arc::new(std::sync::Mutex::new(EngagementGate::new(&cfg.engagement)));
    // Ordered dispatch: a per-chat worker replies to + sends each message
    // before taking the next, so a burst is answered in arrival order while
    // different chats still run in parallel (see forward.rs).
    let sink = Arc::new(TransportSink::new(transport.clone(), gate.clone()));
    let mut forwarder = Forwarder::new(agent, sink);
    loop {
        match rx.recv().await {
            Some(m) => {
                // Dedup first: every message with a guid is recorded (even
                // ones the filters will drop), so a redelivery or a
                // registration replay of it never reaches the agent twice.
                if let Some(guid) = &m.guid {
                    if !seen.mark(guid) {
                        log::debug!("duplicate message (guid {guid}); skipping");
                        continue;
                    }
                }
                if !should_forward(&cfg, &m) {
                    continue;
                }
                // Security gate: owners are auto-pulled from the signed-in
                // account (transport.account_addresses) + configured extras;
                // allowed_senders (if non-empty) restricts who may trigger
                // the webhook. Owners are always allowed.
                let policy = AccessPolicy::new(
                    &cfg.security.owner_addresses,
                    &transport.account_addresses(),
                    &cfg.security.allowed_senders,
                    cfg.security.require_allowed_senders,
                );
                if !policy.allows_sender(m.sender.as_deref()) {
                    log::debug!(
                        "sender {:?} not in allowed_senders; not forwarding",
                        m.sender
                    );
                    continue;
                }
                // Engagement gate: wake word / inline reply to the bot / DM,
                // then the sliding conversation window. Messages that don't
                // engage are silently dropped (no webhook call) — the pump
                // still acknowledged them with receipts.
                let engage = gate.lock().unwrap().decide(&m);
                if engage == Engagement::Skip {
                    log::debug!(
                        "not engaging [{}]: no wake word, reply, or open window",
                        m.chat_name.as_deref().unwrap_or("?")
                    );
                    continue;
                }
                // Enrich with owner context for the agent's system prompt.
                let mut m = m;
                m.is_owner = policy.is_owner(m.sender.as_deref().unwrap_or(""));
                m.owner_addresses = policy.owner_addresses().to_vec();
                // Hand off to the ordered dispatcher: the chat's worker will
                // ask the agent and send the reply (then note the bot's send to
                // keep the conversation window open) without blocking the
                // forwarder or other chats.
                forwarder.dispatch(m);
            }
            // All senders dropped (the pump ended); nothing more to forward.
            None => break,
        }
    }
    Ok(())
}

/// The bridge's basic filtering policy: skip the bot's own echo (always —
/// the agent sees the bot's own actions in the history window instead),
/// honor group_only + chat_filter, and require *some* content — text,
/// attachments, a tapback reaction, or a message event (edit / unsend /
/// membership change; an image-only, reaction-only, or event-only message is
/// still a message). (Security + engagement gating happens after this, in the
/// forwarder.)
fn should_forward(cfg: &SidecarConfig, m: &InboundMessage) -> bool {
    if m.is_from_me {
        return false;
    }
    if cfg.filtering.group_only && !m.is_group {
        return false;
    }
    if !cfg.filtering.chat_filter.is_empty() && !cfg.filtering.chat_filter.contains(&m.chat_id) {
        return false;
    }
    let has_text = m.text.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false);
    has_text || !m.attachments.is_empty() || m.reaction.is_some() || m.event.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{AttachmentInfo, ReactionInfo};

    fn msg(text: Option<&str>) -> InboundMessage {
        InboundMessage {
            chat_id: 1,
            chat_name: Some("Test Chat".into()),
            chat_identifier: None,
            is_group: true,
            sender: Some("tel:+16143183638".into()),
            text: text.map(str::to_string),
            participants: None,
            guid: None,
            is_from_me: false,
            reply_guid: None,
            timestamp: None,
            attachments: Vec::new(),
            reaction: None,
            event: None,
            is_owner: false,
            owner_addresses: Vec::new(),
            bot_handle: None,
            history: Vec::new(),
        }
    }

    /// The basic filter passes anything with *content*: text, attachments, a
    /// tapback reaction, or a message event (edit / unsend) — an image-only,
    /// reaction-only, or event-only message must reach the security +
    /// engagement gates like a written one would.
    #[test]
    fn should_forward_accepts_text_attachments_and_reactions() {
        let cfg = SidecarConfig::default();
        // Plain text.
        assert!(should_forward(&cfg, &msg(Some("hey bot"))));
        // Attachment-only (no text): a picture is still a message.
        let mut pic = msg(None);
        pic.attachments = vec![AttachmentInfo {
            mime: "image/jpeg".into(),
            uti: "public.jpeg".into(),
            name: Some("photo.jpg".into()),
            size: 240_000,
            data_base64: None,
        }];
        assert!(should_forward(&cfg, &pic), "image-only message must pass");
        // Reaction-only (no text): a tapback is still an event.
        let mut rx = msg(None);
        rx.reaction = Some(ReactionInfo {
            reaction: "love".into(),
            added: true,
            target_guid: "TARGET".into(),
            target_text: None,
        });
        assert!(should_forward(&cfg, &rx), "reaction-only message must pass");
        // Event-only (no text): an unsend is still an event.
        let mut ev = msg(None);
        ev.event = Some(crate::transport::MessageEventInfo {
            kind: "unsend".into(),
            target_guid: "TARGET".into(),
            added: Vec::new(),
            removed: Vec::new(),
        });
        assert!(should_forward(&cfg, &ev), "event-only message must pass");
        // Nothing at all: drop.
        assert!(!should_forward(&cfg, &msg(None)), "contentless message must drop");
        // Blank text only: drop.
        assert!(!should_forward(&cfg, &msg(Some("   "))), "blank text must drop");
        // The bot's own echo: always dropped — the agent sees the bot's own
        // actions in the history window instead.
        let mut echo = msg(Some("bot words"));
        echo.is_from_me = true;
        assert!(!should_forward(&cfg, &echo), "bot echo must drop");
    }
}