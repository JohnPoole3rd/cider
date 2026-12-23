//! rustpush-bridge — a Linux-native iMessage sidecar.
//!
//! Wraps [rustpush](https://github.com/OpenBubbles/rustpush) (Apple's private
//! iMessage protocols: APNs, IDS, Messages) and exposes a JSON-lines-over-stdio
//! contract for `bridge.py`. No Mac, no VM — this one process *is* the Apple
//! device.
//!
//!   config.rs    — runtime settings (env) + the fabricated hardware identity (JSON)
//!   os_config.rs — "what device am I?": the OSConfig impl built from that identity
//!   protocol.rs  — the JSON-lines wire contract with the bridge
//!   transport.rs — sign-in, device registration, inbound pump, outbound send
//!
//! The first run is interactive (Apple ID + password + 2FA at /dev/tty); later
//! runs reload persisted state from `IMESSAGE_STATE_DIR` and re-register.

mod config;
mod os_config;
mod protocol;
mod transport;

use std::sync::Arc;

use anyhow::Result;

use config::{HardwareIdentity, SidecarConfig};
use os_config::MacBotConfig;
use transport::ImessageTransport;

#[tokio::main]
async fn main() -> Result<()> {
    // Logs go to stderr; stdout is reserved for the JSON-lines protocol.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stderr)
        .init();

    // 1. Settings + hardware identity -> the device we present to Apple.
    let cfg = SidecarConfig::from_env()?;
    let identity = HardwareIdentity::load(&cfg.hw_identity)?;
    let os_config = MacBotConfig::new(identity, cfg.device_name.clone());

    // 2. Wire the transport: an mpsc channel carries inbound messages from the
    //    rustpush pump to the protocol server.
    let (tx, rx) = tokio::sync::mpsc::channel(256);
    let transport = Arc::new(ImessageTransport::new(cfg, os_config, tx));

    // 3. Sign-in + device registration run in the *background* so the protocol can
    //    serve immediately — the bridge's `initialize` shouldn't block on a slow,
    //    interactive sign-in. First run prompts at /dev/tty; later runs load
    //    persisted state and re-register automatically.
    {
        let t = transport.clone();
        tokio::spawn(async move {
            if let Err(e) = t.connect().await {
                log::error!("background sign-in/registration failed: {}", e.message);
            }
        });
    }

    // 4. Serve the JSON-lines protocol until the bridge closes stdin (then the
    //    bridge's reconnect loop respawns us).
    protocol::serve(transport, rx).await?;
    Ok(())
}