//! cider — a Linux-native iMessage bridge, fully in Rust.
//!
//! One binary, two commands:
//!
//!   * `init`  — fabricate a hardware identity JSON and exit (no sign-in).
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
//!
//! The first `run` is interactive (Apple ID + password + 2FA at /dev/tty); later
//! runs reload persisted state from the config's `device.state_dir` and
//! re-register.

mod agent;
mod config;
mod engagement;
mod identity;
mod keystore;
mod os_config;
mod security;
mod transport;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tokio::sync::mpsc;

use agent::AgentClient;
use config::SidecarConfig;
use engagement::{Engagement, EngagementGate};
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
        /// Write the JSON here (default: hardware-identity.json)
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
    let path = out.unwrap_or_else(|| PathBuf::from("hardware-identity.json"));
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
    println!("Wrote JSON -> {}", path.display());
    Ok(())
}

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
    let identity = HardwareIdentity::load(&cfg.device.hardware_identity)?;
    let os_config = MacBotConfig::new(identity, cfg.device.name.clone());

    // Wire the transport: an mpsc channel carries inbound messages from the
    // rustpush pump to the forwarder below.
    let (tx, mut rx) = mpsc::channel(256);
    let transport = Arc::new(ImessageTransport::new(cfg.clone(), os_config, tx));
    let agent = Arc::new(AgentClient::new(
        cfg.agent.webhook_url.clone(),
        cfg.agent.webhook_headers.clone(),
        cfg.agent.timeout_s,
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
        let delay = cfg.resilience.reconnect_delay_s;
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
    // engagement gates, ask the agent, and send the reply. Each engaged
    // message is handled in its own task so a slow agent can't block the
    // stream.
    //
    // Dedup by message guid: APNs can redeliver the same push (e.g. after a
    // reconnect), and re-forwarding would double-post to the agent.
    let mut seen_guids: std::collections::HashSet<String> = std::collections::HashSet::new();
    // The engagement gate decides WHEN the bot talks (wake word / reply /
    // DM + conversation window). Shared with the reply tasks so the bot's
    // own sends keep the conversation window open.
    let gate = Arc::new(std::sync::Mutex::new(EngagementGate::new(&cfg.engagement)));
    loop {
        match rx.recv().await {
            Some(m) => {
                if !should_forward(&cfg, &m) {
                    continue;
                }
                if let Some(guid) = &m.guid {
                    if !seen_guids.insert(guid.clone()) {
                        log::debug!("duplicate message (guid {guid}); skipping");
                        continue;
                    }
                    // Keep the dedup set bounded: a ~20-person group does at
                    // most a few hundred messages a day, so 10k is ~a month of
                    // headroom; past that, start over (a stale redelivery that
                    // old would be a rare edge case).
                    if seen_guids.len() > 10_000 {
                        seen_guids.clear();
                    }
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
                let t = transport.clone();
                let agent = agent.clone();
                let gate = gate.clone();
                tokio::spawn(async move {
                    let chat = m
                        .chat_name
                        .clone()
                        .unwrap_or_else(|| format!("chat {}", m.chat_id));
                    log::info!(
                        "inbound [{}] {}: {}",
                        chat,
                        m.sender.as_deref().unwrap_or("?"),
                        m.text.as_deref().unwrap_or("").chars().take(80).collect::<String>()
                    );
                    if let Some(reply) = agent.reply(&m).await {
                        match t.send_reply(m.chat_id, reply).await {
                            Ok(guid) => {
                                log::info!("replied to {}", chat);
                                // The bot's reply keeps this chat's
                                // conversation window open and lets the
                                // engagement gate detect inline replies to
                                // it.
                                gate
                                    .lock()
                                    .unwrap()
                                    .note_bot_send(m.chat_id, &guid, std::time::Instant::now());
                            }
                            Err(e) => log::error!("send failed: {e:#}"),
                        }
                    }
                });
            }
            // All senders dropped (the pump ended); nothing more to forward.
            None => break,
        }
    }
    Ok(())
}

/// The bridge's basic filtering policy: skip the bot's own
/// echo, honor group_only + chat_filter, and ignore non-text messages.
/// (Security + engagement gating happens after this, in the forwarder.)
fn should_forward(cfg: &SidecarConfig, m: &InboundMessage) -> bool {
    if cfg.filtering.skip_from_me && m.is_from_me {
        return false;
    }
    if cfg.filtering.group_only && !m.is_group {
        return false;
    }
    if !cfg.filtering.chat_filter.is_empty() && !cfg.filtering.chat_filter.contains(&m.chat_id) {
        return false;
    }
    match &m.text {
        Some(t) => !t.trim().is_empty(),
        None => false,
    }
}