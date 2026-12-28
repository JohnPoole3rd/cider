//! Sidecar runtime configuration.
//!
//! Settings live in an optional `config.yaml` (path via `CIDER_CONFIG`,
//! default `./config.yaml`); every key can be overridden by an environment
//! variable (e.g. `CIDER_AGENT_WEBHOOK_URL`). Built-in defaults keep
//! `cider run` working with no config file at all.
//!
//! Apple credentials are deliberately *not* read from config or env — they
//! are typed at the TTY during the one-time interactive sign-in (see
//! `transport.rs`).

use std::collections::HashMap;
use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

/// Top-level config shape. Every section has working defaults; the YAML file
/// only needs to contain the keys you want to change. Env vars override the
/// file (see `apply_env_overrides`).
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SidecarConfig {
    pub device: DeviceConfig,
    pub agent: AgentConfig,
    pub filtering: FilteringConfig,
    pub engagement: EngagementConfig,
    pub history: HistoryConfig,
    pub vcard: VCardConfig,
    pub security: SecurityConfig,
    pub receipts: ReceiptsConfig,
    pub tools: ToolsConfig,
}

/// What device am I? (identity + where state lives)
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceConfig {
    /// Where tokens / IDS identity / activation state persist between runs.
    /// A leading `~` is expanded. The fabricated hardware identity lives
    /// here too (`hardware-identity.json`), generated on first run.
    pub state_dir: PathBuf,
    /// The device's hostname / display name — what Apple shows for this device
    /// in the account's device list (Messages "this device", appleid.apple.com).
    /// Sent as `device-name` in the IDS registration and `MachineName` in the
    /// private-device-data. Defaults to `cider` so the bot is unmistakable
    /// among the account's devices.
    pub name: String,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            state_dir: PathBuf::from("~/.local/share/cider"),
            name: "cider".to_string(),
        }
    }
}

/// The AI agent webhook: where inbound messages go and how replies come back.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    /// The agent's webhook URL. Each engaging inbound message is POSTed here;
    /// the JSON reply (`{"text": ...}` / `{"reply": ...}` / `{"message": ...}` /
    /// a bare string) is sent back over iMessage. Empty = receive but don't
    /// forward.
    pub webhook_url: String,
    /// Extra headers added to the webhook POST (e.g. an auth token).
    pub webhook_headers: HashMap<String, String>,
    /// How long to wait for the agent to reply before giving up on that
    /// message.
    pub timeout_s: u64,
    /// Wire format for the webhook POST/reply. `generic` (default): the
    /// bridge's own shape (`{"chat_id": ..., "text": ...}` in,
    /// `{"text": ...}` out). `openai`: OpenAI-compatible chat completions
    /// (`{"messages": [...]}` in, `choices[0].message.content` out), for
    /// pointing the bridge straight at an OpenAI-style endpoint.
    #[serde(default)]
    pub provider: String,
    /// Model name for the `openai` provider. Empty = omit (the endpoint
    /// uses its default).
    #[serde(default)]
    pub model: String,
    /// Free-form standing instructions appended to *every* agent call —
    /// persistent guidance the agent should always see (personality, rules,
    /// context) typed once here instead of repeated per message. For the
    /// `openai` provider it is appended to the system message; for `generic`
    /// it rides along as the `extra_context` field of every webhook POST.
    /// Empty = nothing extra is sent.
    #[serde(default)]
    pub extra_context: String,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            webhook_url: String::new(),
            webhook_headers: HashMap::new(),
            timeout_s: 60,
            provider: "generic".to_string(),
            model: String::new(),
            extra_context: String::new(),
        }
    }
}

/// Which chats/messages reach the engagement gate at all. The bot's own
/// echoes are always skipped (not configurable — the agent sees the bot's
/// own actions in the history window instead).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilteringConfig {
    /// Empty = bridge every chat; otherwise only these integer chat ids.
    pub chat_filter: Vec<i64>,
    /// Only engage inside group chats (skip 1:1 DMs entirely).
    pub group_only: bool,
}

impl Default for FilteringConfig {
    fn default() -> Self {
        Self {
            chat_filter: Vec::new(),
            group_only: true,
        }
    }
}

/// When does the bot talk? Emulates a good group-chat bot (e.g. Grok's
/// iMessage bot): it does *not* answer every message. It wakes on a
/// whole-word wake word, on an inline reply to one of its own messages, or
/// (by default) on any 1:1 DM. Once woken in a chat, it stays engaged for a
/// sliding conversation window, so the conversation can continue without
/// repeating the name.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EngagementConfig {
    /// Words that wake the bot in a group chat (whole-word, case-insensitive
    /// match when `case_insensitive`). e.g. "cider" matches "cider, what
    /// time is it?" but not "aciderb".
    pub wake_words: Vec<String>,
    /// Match wake words regardless of casing.
    pub case_insensitive: bool,
    /// How long the conversation window stays open after each engaging
    /// message (sliding: every engaging message extends it). Within the
    /// window, messages forward without needing the wake word again.
    pub window_s: u64,
    /// False = every message in every (filtered) chat engages — the old
    /// "fire on everything" behavior.
    pub require_wake_word: bool,
    /// 1:1 DMs engage without a wake word (the sender is already talking
    /// directly to the bot).
    pub dm_always_engages: bool,
    /// An inline reply to one of the bot's own messages engages, even
    /// without the wake word (reply-to detection via the message's
    /// reply_guid).
    pub respond_to_replies: bool,
}

impl Default for EngagementConfig {
    fn default() -> Self {
        Self {
            wake_words: vec!["cider".to_string()],
            case_insensitive: true,
            window_s: 300,
            require_wake_word: true,
            dm_always_engages: true,
            respond_to_replies: true,
        }
    }
}

/// The chat's history: recorded in full (retention is unbounded — edit/unsend
/// events resolve their chat from it), and — when `context` is on — a bounded
/// slice attached to each webhook POST (oldest first, each entry with its guid)
/// so the agent knows what was said before and can react to / quote-reply to
/// specific past messages instead of only the one that triggered it.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    /// Include the recent-message history in the agent payload (default false
    /// — off means the agent only ever sees the triggering message; the
    /// history is still recorded for edit/unsend resolution either way).
    pub context: bool,
    /// How far back the context window reaches, in seconds (e.g. 86400 = the
    /// past day). Bounds the slice attached to a call; retention is unbounded.
    pub lookback_s: u64,
    /// Cap on the context window's message count (newest kept). Bounds the
    /// slice attached to a call; retention is unbounded.
    pub max_messages: usize,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            context: false,
            lookback_s: 3600,
            max_messages: 50,
        }
    }
}

/// The bot's contact card (vCard): what the agent's `vcard` action shares so
/// people can save the bot with one tap. The card's address is the bot's own
/// signed-in handle (email → EMAIL, phone → TEL, both iMessage-typed); only
/// the presentation is configured here.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VCardConfig {
    /// Share the contact card when the agent asks for it. With this off, the
    /// `vcard` action falls back to a plain message carrying the bot's
    /// address.
    pub enabled: bool,
    /// Display name on the card (FN).
    pub name: String,
    /// Optional photo file (JPEG/PNG/GIF) embedded in the card; empty = no
    /// photo. Read at send time — a missing or unreadable file degrades to a
    /// photo-less card rather than failing the send.
    pub photo: PathBuf,
}

impl Default for VCardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            name: "Cider".to_string(),
            photo: PathBuf::new(),
        }
    }
}

/// Who may talk to the bot. Owner addresses are pulled automatically from
/// the signed-in Apple account (every address on it); `owner_addresses` adds
/// more (e.g. the setup user's other addresses). Owners are always allowed.
/// `allowed_senders` lists who may trigger the agent webhook; by default
/// (`require_allowed_senders: true`) only those senders — plus owners — are
/// forwarded, and setting `require_allowed_senders: false` opens the bot to
/// anyone. The owner list is also injected into the webhook payload so the
/// agent knows whose instructions to trust.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    /// Extra owner addresses (in addition to the ones auto-pulled from the
    /// account). Format-insensitive: `mailto:John@Example.com` and
    /// `john@example.com` key identically.
    pub owner_addresses: Vec<String>,
    /// Senders allowed to trigger the webhook (on top of owners, which are
    /// always allowed). Only consulted when `require_allowed_senders` is
    /// true; with the restriction on, messages from senders not on this list
    /// are received (and acknowledged with receipts) but not forwarded.
    pub allowed_senders: Vec<String>,
    /// Enforce `allowed_senders` (true, the default): only listed senders and
    /// owners trigger the agent webhook. Set false to let anyone message the
    /// bot regardless of the list.
    pub require_allowed_senders: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            owner_addresses: Vec::new(),
            allowed_senders: Vec::new(),
            require_allowed_senders: true,
        }
    }
}

/// Delivery/read receipts: when the bot's device receives a message, send
/// the corresponding receipt back so senders see "Delivered" / "Read" —
/// proof the daemon actually got it.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReceiptsConfig {
    /// Send a delivery receipt (c=101) for received messages.
    pub delivery: bool,
    /// Send a read receipt (c=102) for received messages.
    pub read: bool,
    /// Also acknowledge group-chat messages; when false, receipts go out
    /// for 1:1 chats only (group receipts are barely visible to members
    /// anyway).
    pub groups: bool,
}

impl Default for ReceiptsConfig {
    fn default() -> Self {
        Self {
            delivery: true,
            read: true,
            groups: true,
        }
    }
}

/// What the bot can do. Each flag gates one behavior: most are actions the
/// agent emits (a disabled one is left out of the action contract shown to
/// the model and skipped silently if it emits it anyway), while `auto_rejoin`
/// is performed by the bridge on its own. `none` (stay silent) isn't a tool —
/// it stays available regardless.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// Plain messages (`send`).
    pub send: bool,
    /// Tapback reactions (`react`).
    pub react: bool,
    /// Quoted replies (`reply`).
    pub reply: bool,
    /// Editing messages in place (`edit`).
    pub edit: bool,
    /// Unsending messages (`unsend`).
    pub unsend: bool,
    /// Sharing the bot's contact card (`vcard`).
    pub vcard: bool,
    /// Adding / removing people in the chat (`members`).
    pub members: bool,
    /// Re-add the bot to a group immediately when a membership-change push
    /// shows it was removed. The pushed roster is Apple's ground truth, so
    /// the rejoin only puts the bot back — it never fights the group's real
    /// membership. Fire-and-forget (like receipts). `false` = stay out when
    /// removed (re-add by hand or via the `members` tool).
    pub auto_rejoin: bool,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            send: true,
            react: true,
            reply: true,
            edit: true,
            unsend: true,
            vcard: true,
            members: true,
            auto_rejoin: true,
        }
    }
}

impl SidecarConfig {
    /// Load config: YAML file (if present) then env overrides on top.
    ///
    /// Precedence: env var > config.yaml > built-in default. A malformed
    /// config.yaml is a hard error (fail loudly rather than silently run
    /// with defaults the user didn't ask for).
    pub fn load() -> Result<Self> {
        let path = env::var("CIDER_CONFIG").unwrap_or_else(|_| "config.yaml".to_string());
        let path = PathBuf::from(path);
        let mut cfg = if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading config {}", path.display()))?;
            Self::from_yaml(&text).with_context(|| format!("parsing config {}", path.display()))?
        } else {
            SidecarConfig::default()
        };
        cfg.apply_env_overrides();
        cfg.expand_paths();
        Ok(cfg)
    }

    /// Parse just the YAML (no env, no path expansion) — for tests.
    pub fn from_yaml(text: &str) -> Result<Self> {
        serde_yaml::from_str::<SidecarConfig>(text).context("parsing config YAML")
    }

    /// Expand a leading `~` in the path fields (YAML values may use it).
    fn expand_paths(&mut self) {
        self.device.state_dir = expand_tilde(&self.device.state_dir);
    }

    /// Env vars override the YAML/default values. Every key keeps working
    /// exactly as before the config file existed.
    fn apply_env_overrides(&mut self) {
        if let Some(v) = env::var("CIDER_STATE_DIR").ok() {
            self.device.state_dir = PathBuf::from(v);
        }
        if let Some(v) = env::var("CIDER_DEVICE_NAME").ok() {
            self.device.name = v;
        }

        if let Some(v) = env::var("CIDER_AGENT_WEBHOOK_URL").ok() {
            self.agent.webhook_url = v;
        }
        if let Some(v) = env::var("CIDER_AGENT_WEBHOOK_HEADERS").ok() {
            if let Ok(headers) = serde_json::from_str::<HashMap<String, String>>(&v) {
                self.agent.webhook_headers = headers;
            }
        }
        if let Some(v) = env_u64("CIDER_AGENT_TIMEOUT_S") {
            self.agent.timeout_s = v;
        }

        if let Some(v) = env::var("CIDER_AGENT_PROVIDER").ok() {
            self.agent.provider = v;
        }
        if let Some(v) = env::var("CIDER_AGENT_MODEL").ok() {
            self.agent.model = v;
        }
        if let Some(v) = env::var("CIDER_AGENT_EXTRA_CONTEXT").ok() {
            self.agent.extra_context = v;
        }

        if let Some(v) = env_list("CIDER_CHAT_FILTER") {
            self.filtering.chat_filter = v.iter().filter_map(|s| s.trim().parse::<i64>().ok()).collect();
        }
        if let Some(v) = env_bool("CIDER_GROUP_ONLY") {
            self.filtering.group_only = v;
        }

        if let Some(v) = env_list("CIDER_WAKE_WORDS") {
            self.engagement.wake_words = v;
        }
        if let Some(v) = env_u64("CIDER_ENGAGEMENT_WINDOW_S") {
            self.engagement.window_s = v;
        }
        if let Some(v) = env_bool("CIDER_REQUIRE_WAKE_WORD") {
            self.engagement.require_wake_word = v;
        }
        if let Some(v) = env_bool("CIDER_DM_ALWAYS_ENGAGES") {
            self.engagement.dm_always_engages = v;
        }
        if let Some(v) = env_bool("CIDER_RESPOND_TO_REPLIES") {
            self.engagement.respond_to_replies = v;
        }

        if let Some(v) = env_bool("CIDER_HISTORY_CONTEXT") {
            self.history.context = v;
        }
        if let Some(v) = env_u64("CIDER_HISTORY_LOOKBACK_S") {
            self.history.lookback_s = v;
        }
        if let Some(v) = env::var("CIDER_HISTORY_MAX_MESSAGES").ok().and_then(|v| v.trim().parse().ok()) {
            self.history.max_messages = v;
        }

        if let Some(v) = env_bool("CIDER_VCARD_ENABLED") {
            self.vcard.enabled = v;
        }
        if let Some(v) = env::var("CIDER_VCARD_NAME").ok().filter(|s| !s.trim().is_empty()) {
            self.vcard.name = v;
        }
        if let Some(v) = env::var("CIDER_VCARD_PHOTO").ok() {
            self.vcard.photo = v.into();
        }

        if let Some(v) = env_list("CIDER_OWNER_ADDRESSES") {
            self.security.owner_addresses = v;
        }
        if let Some(v) = env_list("CIDER_ALLOWED_SENDERS") {
            self.security.allowed_senders = v;
        }
        if let Some(v) = env_bool("CIDER_REQUIRE_ALLOWED_SENDERS") {
            self.security.require_allowed_senders = v;
        }

        if let Some(v) = env_bool("CIDER_DELIVERY_RECEIPT") {
            self.receipts.delivery = v;
        }
        if let Some(v) = env_bool("CIDER_READ_RECEIPT") {
            self.receipts.read = v;
        }
        if let Some(v) = env_bool("CIDER_GROUP_RECEIPTS") {
            self.receipts.groups = v;
        }

        if let Some(v) = env_bool("CIDER_TOOL_SEND") {
            self.tools.send = v;
        }
        if let Some(v) = env_bool("CIDER_TOOL_REACT") {
            self.tools.react = v;
        }
        if let Some(v) = env_bool("CIDER_TOOL_REPLY") {
            self.tools.reply = v;
        }
        if let Some(v) = env_bool("CIDER_TOOL_EDIT") {
            self.tools.edit = v;
        }
        if let Some(v) = env_bool("CIDER_TOOL_UNSEND") {
            self.tools.unsend = v;
        }
        if let Some(v) = env_bool("CIDER_TOOL_VCARD") {
            self.tools.vcard = v;
        }
        if let Some(v) = env_bool("CIDER_TOOL_MEMBERS") {
            self.tools.members = v;
        }

        if let Some(v) = env_bool("CIDER_TOOL_AUTO_REJOIN") {
            self.tools.auto_rejoin = v;
        }
    }
}

/// Expand a leading `~` to `$HOME` (or leave the path alone if there's no
/// home to expand to).
fn expand_tilde(path: &PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = s.strip_prefix("~/") {
        if let Ok(home) = env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    path.clone()
}

// ------------------------------------------------------------------ env helpers

fn env_u64(key: &str) -> Option<u64> {
    env::var(key).ok().and_then(|v| v.trim().parse().ok())
}

fn env_bool(key: &str) -> Option<bool> {
    match env::var(key) {
        Ok(v) => Some(matches!(
            v.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )),
        Err(_) => None,
    }
}

/// Comma-separated list env var -> trimmed non-empty items.
fn env_list(key: &str) -> Option<Vec<String>> {
    env::var(key).ok().map(|v| {
        v.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sample config.yaml parses, and its values land in the right
    /// sections (this is the shape shipped at the repo root).
    #[test]
    fn yaml_config_parses_into_sections() {
        let yaml = r#"
device:
  name: cider
  state_dir: ~/.local/share/cider

agent:
  webhook_url: "http://localhost:8088/imessage"
  timeout_s: 90
  extra_context: "keep it terse"

filtering:
  group_only: false

engagement:
  wake_words: ["cider", "hey cider"]
  window_s: 600

history:
  context: true
  lookback_s: 86400
  max_messages: 100

vcard:
  enabled: true
  name: "Cider Bot"

security:
  owner_addresses: ["john@example.com"]
  allowed_senders: ["david@example.com"]

receipts:
  read: false
  groups: false

tools:
  send: false
  members: true
  auto_rejoin: false
"#;
        let cfg = SidecarConfig::from_yaml(yaml).expect("yaml parses");
        assert_eq!(cfg.device.name, "cider");
        assert_eq!(cfg.agent.webhook_url, "http://localhost:8088/imessage");
        assert_eq!(cfg.agent.timeout_s, 90);
        assert_eq!(cfg.agent.extra_context, "keep it terse");
        assert!(!cfg.filtering.group_only);
        assert_eq!(cfg.engagement.wake_words, vec!["cider", "hey cider"]);
        assert_eq!(cfg.engagement.window_s, 600);
        assert!(cfg.history.context);
        assert_eq!(cfg.history.lookback_s, 86400);
        assert_eq!(cfg.history.max_messages, 100);
        assert!(cfg.vcard.enabled);
        assert_eq!(cfg.vcard.name, "Cider Bot");
        assert_eq!(cfg.security.owner_addresses, vec!["john@example.com"]);
        assert_eq!(cfg.security.allowed_senders, vec!["david@example.com"]);
        assert!(!cfg.receipts.read);
        assert!(cfg.receipts.delivery); // default kept
        assert!(!cfg.receipts.groups);
        assert!(!cfg.tools.send);
        assert!(cfg.tools.members);
        assert!(cfg.tools.react && cfg.tools.vcard); // defaults kept
        assert!(!cfg.tools.auto_rejoin);
        // Untouched sections keep their defaults.
        assert!(cfg.engagement.require_wake_word);
        assert!(cfg.engagement.dm_always_engages);
        assert!(cfg.engagement.respond_to_replies);
        assert!(cfg.engagement.case_insensitive);
    }

    /// An empty/minimal config falls back to working defaults — `cider run`
    /// must work with no file at all.
    #[test]
    fn minimal_config_uses_defaults() {
        let cfg = SidecarConfig::from_yaml("{}").expect("empty yaml parses");
        assert_eq!(cfg.device.name, "cider");
        assert_eq!(cfg.device.state_dir, PathBuf::from("~/.local/share/cider"));
        assert_eq!(cfg.agent.timeout_s, 60);
        assert!(cfg.filtering.group_only);
        assert_eq!(cfg.engagement.wake_words, vec!["cider"]);
        assert_eq!(cfg.engagement.window_s, 300);
        // Attaching the history to the payload is opt-in: off by default,
        // with a 1h window / 50-message cap.
        assert!(!cfg.history.context);
        assert_eq!(cfg.history.lookback_s, 3600);
        assert_eq!(cfg.history.max_messages, 50);
        // The contact card ships enabled under a default name.
        assert!(cfg.vcard.enabled);
        assert_eq!(cfg.vcard.name, "Cider");
        assert!(cfg.receipts.delivery && cfg.receipts.read);
        // Group acks ship on by default; set `receipts.groups: false` for
        // 1:1-only receipts.
        assert!(cfg.receipts.groups);
        // Every tool ships enabled.
        assert!(
            cfg.tools.send
                && cfg.tools.react
                && cfg.tools.reply
                && cfg.tools.edit
                && cfg.tools.unsend
                && cfg.tools.vcard
                && cfg.tools.members
        );
        // Auto-rejoin ships on by default.
        assert!(cfg.tools.auto_rejoin);
    }

    /// Env vars override the tools toggles (`CIDER_TOOL_*`).
    #[test]
    fn tools_env_overrides() {
        std::env::set_var("CIDER_TOOL_MEMBERS", "false");
        std::env::set_var("CIDER_TOOL_VCARD", "true");
        let mut cfg = SidecarConfig::from_yaml("{}").expect("empty yaml parses");
        cfg.apply_env_overrides();
        assert!(!cfg.tools.members);
        assert!(cfg.tools.vcard);
        // Untouched toggles keep their defaults.
        assert!(cfg.tools.send && cfg.tools.react && cfg.tools.reply && cfg.tools.edit && cfg.tools.unsend);
        std::env::remove_var("CIDER_TOOL_MEMBERS");
        std::env::remove_var("CIDER_TOOL_VCARD");
    }

    /// A typo'd key is a hard error (deny_unknown_fields) rather than being
    /// silently ignored.
    #[test]
    fn unknown_key_is_rejected() {
        let err = SidecarConfig::from_yaml("device:\n  host_name: cider\n")
            .expect_err("unknown key should fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("host_name"), "{msg}");
    }

    /// Tilde expansion for the path fields.
    #[test]
    fn tilde_paths_expand() {
        let mut cfg =
            SidecarConfig::from_yaml("device:\n  state_dir: ~/.local/share/cider\n")
                .expect("yaml parses");
        cfg.expand_paths();
        // With HOME set in the test env, ~ becomes the home dir; either way
        // the result must not start with "~/" anymore.
        assert!(!cfg.device.state_dir.to_string_lossy().starts_with("~/"));
        assert!(cfg.device.state_dir.to_string_lossy().ends_with(".local/share/cider"));
    }
}
