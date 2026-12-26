//! When to talk: the engagement gate.
//!
//! Emulates how a good group-chat bot (e.g. Grok's iMessage bot) behaves —
//! it does *not* answer every message. It wakes on:
//!
//!   1. a whole-word **wake word** ("cider, what time is it?"),
//!   2. an **inline reply** to one of the bot's own messages,
//!   3. any **1:1 DM** (the sender is already talking directly to it),
//!
//! and once woken in a chat, it stays engaged for a **sliding conversation
//! window**: subsequent messages in that chat forward without needing the
//! wake word again, so a conversation can continue naturally ("what about
//! tomorrow?" needs no name). Every engaging message extends the window.
//!
//! Messages that don't engage are silently dropped — no webhook call, no
//! reply — but the bot's device still acknowledges them (receipts, see
//! `transport.rs`).
//!
//! On (re)start, Apple re-delivers recent chat history as a replay burst.
//! The gate's **replay guard** drops any message *sent before this run
//! started* — it's history the pump has already folded into the chat's
//! context window, not new activity to reply to — so a restart doesn't
//! turn into a flood of replies to the whole backlog.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;

use crate::config::EngagementConfig;
use crate::transport::InboundMessage;

/// What the gate decided for one inbound message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engagement {
    /// Forward to the agent webhook.
    Engage,
    /// Quietly drop (no webhook call).
    Skip,
}

/// How many recent bot message guids to track per chat for reply detection.
const MAX_TRACKED_GUIDS: usize = 50;

/// True if the message looks like conversation *backlog*: older than
/// `max_age_s` at wall-clock `now`. When the device registers, Apple
/// re-delivers recent chat history — those replays carry the messages'
/// *original* send times, so age is the reliable signal. Messages with no
/// timestamp, or a future one (clock skew), are treated as new.
pub fn is_backlog(m: &InboundMessage, now: SystemTime, max_age_s: u64) -> bool {
    if max_age_s == 0 {
        return false;
    }
    let Some(ts_ms) = m.timestamp else {
        return false;
    };
    let Some(sent) = UNIX_EPOCH.checked_add(Duration::from_millis(ts_ms)) else {
        return false;
    };
    // A future timestamp (clock skew) is an Err from duration_since —
    // treat it as new rather than dropping it.
    now.duration_since(sent)
        .map_or(false, |age| age.as_secs() > max_age_s)
}

/// The per-chat engagement state machine. Not `Send`-shared internally —
/// callers wrap it in a mutex if messages are handled concurrently.
pub struct EngagementGate {
    wake_patterns: Vec<Regex>,
    window: Duration,
    require_wake_word: bool,
    dm_always_engages: bool,
    respond_to_replies: bool,
    max_age_s: u64,
    /// This run's start time — the replay high-water mark. A message sent
    /// before this is registration-replay history, not new activity (see
    /// `decide_at` step 0).
    started_at: SystemTime,
    /// Per-chat: when the conversation window closes.
    engaged_until: HashMap<i64, Instant>,
    /// Per-chat: recent bot message guids (lowercased), for inline-reply
    /// detection.
    recent_bot_guids: HashMap<i64, VecDeque<String>>,
}

impl EngagementGate {
    pub fn new(cfg: &EngagementConfig) -> Self {
        let wake_patterns = cfg
            .wake_words
            .iter()
            .filter_map(|w| {
                let trimmed = w.trim();
                if trimmed.is_empty() {
                    return None;
                }
                // Whole-word match: "cider" hits "cider, what time" but not
                // "aciderb"; regex \b treats digits/underscore as word chars,
                // which is what we want for names like "cider2".
                let core = if cfg.case_insensitive {
                    format!("(?i){}", regex::escape(trimmed))
                } else {
                    regex::escape(trimmed)
                };
                Regex::new(&format!(r"\b{core}\b")).ok()
            })
            .collect();
        Self {
            wake_patterns,
            window: Duration::from_secs(cfg.window_s.max(1)),
            require_wake_word: cfg.require_wake_word,
            dm_always_engages: cfg.dm_always_engages,
            respond_to_replies: cfg.respond_to_replies,
            max_age_s: cfg.max_age_s,
            started_at: SystemTime::now(),
            engaged_until: HashMap::new(),
            recent_bot_guids: HashMap::new(),
        }
    }

    /// Decide whether to forward, using the real clock.
    pub fn decide(&mut self, m: &InboundMessage) -> Engagement {
        self.decide_at(m, Instant::now())
    }

    /// Decide whether to forward at a caller-supplied instant — lets tests
    /// drive the conversation-window clock without sleeping.
    pub fn decide_at(&mut self, m: &InboundMessage, now: Instant) -> Engagement {
        // 0. Replay guard: a message sent *before this run started* is
        //    registration-replay history, not new activity — the pump has
        //    already recorded it in the chat's context window, so it must
        //    not engage (or open a conversation window), however recent it
        //    looks. This is what stops the "replies to the whole backlog"
        //    flood on restart: max_age_s alone misses replays sent within
        //    the last few minutes (e.g. while the daemon was restarting),
        //    and DMs would otherwise always engage.
        if let Some(ts_ms) = m.timestamp {
            if let Some(sent) = UNIX_EPOCH.checked_add(Duration::from_millis(ts_ms)) {
                if sent < self.started_at {
                    return Engagement::Skip;
                }
            }
        }

        // 1. Backlog: the registration replay carries original send
        //    times, so anything older than max_age_s is context, not a new
        //    message to reply to — and must not open a conversation window.
        if is_backlog(m, SystemTime::now(), self.max_age_s) {
            return Engagement::Skip;
        }

        // A message with no text has nothing to wake on (and nothing to
        // forward) unless the whole wake-word requirement is off.
        let has_text = m.text.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false);

        // 2. Conversation window already open for this chat? Keep it open
        //    (sliding) and engage — no wake word needed.
        if let Some(until) = self.engaged_until.get(&m.chat_id) {
            if *until > now {
                self.engaged_until.insert(m.chat_id, now + self.window);
                return Engagement::Engage;
            }
        }

        // 3. No wake-word requirement: everything engages (the old
        //    "fire on every message" behavior).
        if !self.require_wake_word && has_text {
            self.open_window(m.chat_id, now);
            return Engagement::Engage;
        }

        // Without text there's nothing to wake on or reply to.
        if !has_text {
            return Engagement::Skip;
        }
        let text = m.text.as_deref().unwrap();

        // 4. 1:1 DMs engage without a wake word.
        if !m.is_group && self.dm_always_engages {
            self.open_window(m.chat_id, now);
            return Engagement::Engage;
        }

        // 5. Inline reply to one of the bot's own recent messages.
        if self.respond_to_replies {
            if let Some(rg) = &m.reply_guid {
                let engaged = self
                    .recent_bot_guids
                    .get(&m.chat_id)
                    .map_or(false, |q| q.iter().any(|g| g.eq_ignore_ascii_case(rg)));
                if engaged {
                    self.open_window(m.chat_id, now);
                    return Engagement::Engage;
                }
            }
        }

        // 6. Wake word (whole-word, case-insensitive when configured).
        if self.wake_patterns.iter().any(|re| re.is_match(text)) {
            self.open_window(m.chat_id, now);
            return Engagement::Engage;
        }

        Engagement::Skip
    }

    /// Record that the bot sent a message in this chat: track its guid for
    /// inline-reply detection, and treat the bot's own reply as activity
    /// that keeps the conversation window open.
    pub fn note_bot_send(&mut self, chat_id: i64, guid: &str, now: Instant) {
        let guids = self.recent_bot_guids.entry(chat_id).or_default();
        guids.push_back(guid.to_lowercase());
        while guids.len() > MAX_TRACKED_GUIDS {
            guids.pop_front();
        }
        self.engaged_until.insert(chat_id, now + self.window);
    }

    fn open_window(&mut self, chat_id: i64, now: Instant) {
        self.engaged_until.insert(chat_id, now + self.window);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(chat_id: i64, is_group: bool, text: &str) -> InboundMessage {
        InboundMessage {
            chat_id,
            chat_name: None,
            chat_identifier: None,
            is_group,
            sender: Some("mailto:friend@example.com".into()),
            text: Some(text.into()),
            participants: None,
            guid: None,
            is_from_me: false,
            reply_guid: None,
            timestamp: None,
            is_owner: false,
            owner_addresses: Vec::new(),
            history: Vec::new(),
        }
    }

    fn gate(wake_words: &[&str]) -> EngagementGate {
        let cfg = EngagementConfig {
            wake_words: wake_words.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        EngagementGate::new(&cfg)
    }

    #[test]
    fn wake_word_matches_whole_word_case_insensitive() {
        let mut g = gate(&["cider"]);
        let t0 = Instant::now();
        // Named directly -> engage.
        assert_eq!(g.decide_at(&msg(1, true, "cider, what time is it?"), t0), Engagement::Engage);
        // Casing doesn't matter.
        let mut g2 = gate(&["cider"]);
        assert_eq!(
            g2.decide_at(&msg(2, true, "CIDER: any updates?"), t0),
            Engagement::Engage
        );
        // Not a whole word -> no wake (and no window, so it must skip).
        let mut g3 = gate(&["cider"]);
        assert_eq!(
            g3.decide_at(&msg(3, true, "aciderb note"), t0),
            Engagement::Skip
        );
        // Punctuation around the word is fine.
        let mut g4 = gate(&["cider"]);
        assert_eq!(
            g4.decide_at(&msg(4, true, "(cider) you there?"), t0),
            Engagement::Engage
        );
    }

    #[test]
    fn conversation_window_keeps_chat_open_then_expires() {
        let mut g = gate(&["cider"]);
        let t0 = Instant::now();
        // Wake on the name ...
        assert_eq!(g.decide_at(&msg(1, true, "cider hello"), t0), Engagement::Engage);
        // ... then continue the conversation WITHOUT the name, inside the
        // window (default 300s).
        assert_eq!(
            g.decide_at(&msg(1, true, "what about tomorrow?"), t0 + Duration::from_secs(60)),
            Engagement::Engage
        );
        // The window slides: this message re-opened it, so 4 minutes after
        // the *second* message is still engaged.
        assert_eq!(
            g.decide_at(&msg(1, true, "and the day after?"), t0 + Duration::from_secs(240)),
            Engagement::Engage
        );
        // ... but once the window lapses, a name-less message is skipped.
        assert_eq!(
            g.decide_at(
                &msg(1, true, "still there?"),
                t0 + Duration::from_secs(240 + 301)
            ),
            Engagement::Skip
        );
        // ... and a fresh wake word re-opens it.
        assert_eq!(
            g.decide_at(
                &msg(1, true, "cider, back again"),
                t0 + Duration::from_secs(240 + 400)
            ),
            Engagement::Engage
        );
    }

    #[test]
    fn window_is_per_chat() {
        let mut g = gate(&["cider"]);
        let t0 = Instant::now();
        assert_eq!(g.decide_at(&msg(1, true, "cider hello"), t0), Engagement::Engage);
        // A different chat with no wake word is not engaged by chat 1's window.
        assert_eq!(
            g.decide_at(&msg(2, true, "random group chatter"), t0),
            Engagement::Skip
        );
    }

    #[test]
    fn inline_reply_to_bot_engages_without_wake_word() {
        let t0 = Instant::now();
        let mut g = gate(&["cider"]);
        // Bot sends a message in chat 1 (guid tracked for reply detection);
        // note_bot_send also opens a window, so expire it to isolate the
        // reply check.
        g.note_bot_send(1, "GUID-ONE", t0);
        let mut reply = msg(1, true, "yes please");
        reply.reply_guid = Some("guid-one".into()); // case-insensitive match
        assert_eq!(
            g.decide_at(&reply, t0 + Duration::from_secs(301)),
            Engagement::Engage
        );
        // A reply to someone *else's* message does not engage (window from
        // note_bot_send expired; no wake word; reply guid doesn't match).
        let mut g2 = gate(&["cider"]);
        g2.note_bot_send(2, "GUID-TWO", t0);
        let mut other = msg(2, true, "sounds good");
        other.reply_guid = Some("SOMEONE-ELSES-GUID".into());
        assert_eq!(
            g2.decide_at(&other, t0 + Duration::from_secs(301)),
            Engagement::Skip
        );
    }

    #[test]
    fn dms_engage_without_wake_word() {
        let mut g = gate(&["cider"]);
        let t0 = Instant::now();
        assert_eq!(
            g.decide_at(&msg(5, false, "hey, quick question"), t0),
            Engagement::Engage
        );
    }

    #[test]
    fn no_wake_word_required_mode_engages_everything() {
        let cfg = EngagementConfig {
            require_wake_word: false,
            ..Default::default()
        };
        let mut g = EngagementGate::new(&cfg);
        let t0 = Instant::now();
        assert_eq!(
            g.decide_at(&msg(6, true, "completely unrelated chatter"), t0),
            Engagement::Engage
        );
    }

    #[test]
    fn textless_messages_do_not_wake() {
        let mut g = gate(&["cider"]);
        let t0 = Instant::now();
        let mut m = msg(7, true, "");
        m.text = None;
        assert_eq!(g.decide_at(&m, t0), Engagement::Skip);
    }

    #[test]
    fn old_backlog_is_skipped_but_new_messages_engage() {
        // Simulate the registration replay: an hour-old message WITH the
        // wake word is conversation backlog, not a new message.
        let mut g = gate(&["cider"]);
        let t0 = Instant::now();
        let wall = SystemTime::now();
        let ms_ago = |secs: u64| {
            (wall - Duration::from_secs(secs))
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
        };
        let mut old = msg(1, true, "cider, what time is it?");
        old.timestamp = Some(ms_ago(3600));
        assert_eq!(g.decide_at(&old, t0), Engagement::Skip);
        // ... and it must not have opened a conversation window: a
        // name-less follow-up in the same chat is also skipped.
        assert_eq!(
            g.decide_at(&msg(1, true, "still there?"), t0),
            Engagement::Skip
        );

        // A message sent after this run started engages normally. The +1s
        // margin keeps it clearly past the gate's start-time high-water mark
        // even though message timestamps are ms-truncated while started_at is
        // full-precision (a message sent exactly at startup could otherwise
        // truncate to a hair below it).
        let mut fresh = msg(2, true, "cider, hello");
        fresh.timestamp = Some(wall.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64 + 1_000);
        assert_eq!(g.decide_at(&fresh, t0), Engagement::Engage);

        // No timestamp = can't age it = treat as new.
        let mut no_ts = msg(3, true, "cider, hey");
        no_ts.timestamp = None;
        assert_eq!(g.decide_at(&no_ts, t0), Engagement::Engage);
    }

    #[test]
    fn backlog_age_respects_threshold_and_clock_skew() {
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let ts = |secs: u64| wall.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64 - secs * 1000;
        let m = |timestamp: Option<u64>| InboundMessage {
            timestamp,
            ..msg(1, true, "x")
        };
        // Older than the 900s default -> backlog.
        assert!(is_backlog(&m(Some(ts(3600))), wall, 900));
        // Younger -> new.
        assert!(!is_backlog(&m(Some(ts(60))), wall, 900));
        // No timestamp -> can't age it -> new.
        assert!(!is_backlog(&m(None), wall, 900));
        // Future timestamp (clock skew) -> new, not backlog.
        let future = wall + Duration::from_secs(120);
        let future_ms = future.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        assert!(!is_backlog(&m(Some(future_ms)), wall, 900));
        // max_age_s = 0 disables the filter entirely.
        assert!(!is_backlog(&m(Some(ts(999_999))), wall, 0));
    }

    /// The replay guard: a message sent *before this run started* is
    /// registration-replay history — it must not engage, even a DM (which
    /// would otherwise always engage). Messages sent after startup (or with
    /// no timestamp to judge) engage as usual.
    #[test]
    fn messages_from_before_this_run_do_not_engage() {
        let mut gate = gate(&["cider"]);
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let dm_at = |ts: u64| InboundMessage {
            timestamp: Some(ts),
            ..msg(1, false, "hey there") // DM -> would always engage
        };
        // Sent an hour before this run started -> replay history -> skip.
        assert_eq!(
            gate.decide_at(&dm_at(now_ms - 3_600_000), Instant::now()),
            Engagement::Skip,
            "pre-startup replays must not engage"
        );
        // Sent after startup -> new activity -> engage (DM rule).
        assert_eq!(
            gate.decide_at(&dm_at(now_ms + 60_000), Instant::now()),
            Engagement::Engage
        );
        // No timestamp -> can't judge age -> engage as before.
        assert_eq!(
            gate.decide_at(&msg(2, false, "hi"), Instant::now()),
            Engagement::Engage
        );
    }
}
