//! When to talk: the engagement gate.
//!
//! Emulates how a good group-chat bot (e.g. Grok's iMessage bot) behaves —
//! it does *not* answer every message. It wakes on:
//!
//!   1. a whole-word **wake word** ("cider, what time is it?"),
//!   2. a **message event** — someone **editing or unsending** a message
//!      (the event carries the changed message's guid as its target; the bot
//!      wakes on the change itself and decides whether to act, so even your
//!      own edits/unsends wake it),
//!   3. an **inline reply** to one of the bot's own messages — including a
//!      **tapback reaction** on one (a reaction carries the reacted-to
//!      message's guid as its reply target),
//!   4. any **1:1 DM** (the sender is already talking directly to it),
//!
//! and once woken in a chat, it stays engaged for a **sliding conversation
//! window**: subsequent messages in that chat forward without needing the
//! wake word again, so a conversation can continue naturally ("what about
//! tomorrow?" needs no name). Every engaging message extends the window.
//!
//! Text, attachments (images/files), reactions, and message events (edits /
//! unsends) all count as message content — an image-only, reaction-only, or
//! event-only message engages like a written one would.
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

/// The per-chat engagement state machine. Not `Send`-shared internally —
/// callers wrap it in a mutex if messages are handled concurrently.
pub struct EngagementGate {
    wake_patterns: Vec<Regex>,
    window: Duration,
    require_wake_word: bool,
    dm_always_engages: bool,
    respond_to_replies: bool,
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
        //    flood on restart: replays sent within the last few minutes
        //    (e.g. while the daemon was restarting) would otherwise engage,
        //    and DMs would always engage.
        if let Some(ts_ms) = m.timestamp {
            if let Some(sent) = UNIX_EPOCH.checked_add(Duration::from_millis(ts_ms)) {
                if sent < self.started_at {
                    return Engagement::Skip;
                }
            }
        }

        // A message has *content* if it carries text, attachments, is a
        // tapback reaction, or is a message event (edit / unsend) — an
        // image-only, reaction-only, or event-only message still engages (a
        // photo is a message; so is a ❤️ on one of the bot's; so is someone
        // changing or removing one).
        let has_text = m.text.as_deref().map(|t| !t.trim().is_empty()).unwrap_or(false);
        let has_content =
            has_text || !m.attachments.is_empty() || m.reaction.is_some() || m.event.is_some();

        // 1. Conversation window already open for this chat? Keep it open
        //    (sliding) and engage — no wake word needed.
        if let Some(until) = self.engaged_until.get(&m.chat_id) {
            if *until > now {
                self.engaged_until.insert(m.chat_id, now + self.window);
                return Engagement::Engage;
            }
        }

        // 2. No wake-word requirement: everything engages (the old
        //    "fire on every message" behavior).
        if !self.require_wake_word && has_content {
            self.open_window(m.chat_id, now);
            return Engagement::Engage;
        }

        // With neither text nor attachments nor a reaction there's nothing
        // to wake on or reply to.
        if !has_content {
            return Engagement::Skip;
        }

        // 3. A message event — an edit, an unsend, or a membership change —
        //    wakes the bot on the change itself, in groups and DMs alike, even
        //    when the changed thing isn't one of the bot's (e.g. you fixing or
        //    removing your own text, or someone joining/leaving the group). For
        //    edits/unsens the event's target guid travels with the message, so
        //    the agent can reply to / edit / unsend exactly that message; the
        //    bot then decides whether to act on it.
        if m.event.is_some() {
            self.open_window(m.chat_id, now);
            return Engagement::Engage;
        }

        // 4. 1:1 DMs engage without a wake word.
        if !m.is_group && self.dm_always_engages {
            self.open_window(m.chat_id, now);
            return Engagement::Engage;
        }

        // 5. Inline reply to one of the bot's own recent messages. (A
        //    reaction carries the reacted-to message's guid as its reply
        //    target, so tapping back on one of the bot's messages engages.)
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

        // 6. Wake word (whole-word, case-insensitive when configured) — only
        //    messages with text can carry one.
        if let Some(text) = m.text.as_deref() {
            if self.wake_patterns.iter().any(|re| re.is_match(text)) {
                self.open_window(m.chat_id, now);
                return Engagement::Engage;
            }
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
            attachments: Vec::new(),
            reaction: None,
            event: None,
            is_owner: false,
            owner_addresses: Vec::new(),
            bot_handle: None,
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

    /// Attachments and reactions count as message *content*: an image-only
    /// message engages like a written one would (DM rule, or an open
    /// window), and a tapback on one of the bot's messages engages via the
    /// inline-reply rule (a reaction carries the reacted-to guid as its
    /// reply target).
    #[test]
    fn attachments_and_reactions_count_as_content() {
        let t0 = Instant::now();
        // Image-only DM (no text): the DM rule still engages it.
        let mut g = gate(&["cider"]);
        let mut pic = msg(1, false, "");
        pic.text = None;
        pic.attachments = vec![crate::transport::AttachmentInfo {
            mime: "image/jpeg".into(),
            uti: "public.jpeg".into(),
            name: Some("photo.jpg".into()),
            size: 240_000,
            data_base64: None,
        }];
        assert_eq!(
            g.decide_at(&pic, t0),
            Engagement::Engage,
            "image-only DM must engage"
        );

        // Image-only *group* message with no window/target: nothing to wake
        // on (no text for a wake word), so it stays quiet until the window
        // opens or someone replies to the bot.
        let mut g = gate(&["cider"]);
        let mut pic = msg(2, true, "");
        pic.text = None;
        pic.attachments = vec![crate::transport::AttachmentInfo {
            mime: "image/jpeg".into(),
            uti: "public.jpeg".into(),
            name: None,
            size: 240_000,
            data_base64: None,
        }];
        assert_eq!(
            g.decide_at(&pic, t0),
            Engagement::Skip,
            "image-only group message must not wake the bot"
        );
        // ... but once the conversation window is open, it engages.
        g.note_bot_send(2, "BOT-GUID", t0); // opens the window for chat 2
        assert_eq!(
            g.decide_at(&pic, t0),
            Engagement::Engage,
            "image-only message engages inside an open window"
        );

        // Reaction-only message (no text): engages when it targets one of
        // the bot's own messages (reply-to rule), stays quiet otherwise.
        let mut g = gate(&["cider"]);
        let mut rx = msg(3, true, "");
        rx.text = None;
        rx.reaction = Some(crate::transport::ReactionInfo {
            reaction: "love".into(),
            added: true,
            target_guid: "BOT-MSG".into(),
            target_text: Some("bot's message".into()),
        });
        rx.reply_guid = Some("BOT-MSG".into()); // transport sets this for reactions
        // Bot has not sent anything in this chat yet -> no engagement.
        assert_eq!(
            g.decide_at(&rx, t0),
            Engagement::Skip,
            "reaction to a non-bot message must not engage"
        );
        // Bot sends a message; the same reaction now targets it -> engage.
        g.note_bot_send(3, "BOT-MSG", t0);
        assert_eq!(
            g.decide_at(&rx, t0),
            Engagement::Engage,
            "reaction to a bot message must engage"
        );
    }

    /// Message events (edit / unsend) are wake-able: the change itself
    /// engages the gate — whoever made it, even with no text at all
    /// (unsend), and even after the conversation window has lapsed.
    #[test]
    fn edit_and_unsend_events_are_wakeable() {
        let t0 = Instant::now();
        let expired = t0 + Duration::from_secs(301); // note_bot_send's window lapsed

        // An edit of one of the bot's messages engages.
        let mut g = gate(&["cider"]);
        g.note_bot_send(1, "BOT-MSG", t0);
        let mut edit = msg(1, true, "corrected text");
        edit.event = Some(crate::transport::MessageEventInfo {
            kind: "edit".into(),
            target_guid: "BOT-MSG".into(),
            added: Vec::new(),
            removed: Vec::new(),
        });
        edit.reply_guid = Some("BOT-MSG".into()); // transport sets this for events
        assert_eq!(
            g.decide_at(&edit, expired),
            Engagement::Engage,
            "an edit of a bot message must engage"
        );
        // ... and the event opened a conversation window: a name-less
        // follow-up in the same chat continues without re-waking.
        assert_eq!(
            g.decide_at(
                &msg(1, true, "thanks"),
                expired + Duration::from_secs(60)
            ),
            Engagement::Engage,
            "an event must open the conversation window"
        );

        // An unsend of one of the bot's messages — no text at all — engages
        // too: the event itself is the content.
        let mut g = gate(&["cider"]);
        g.note_bot_send(2, "BOT-MSG2", t0);
        let mut un = msg(2, true, "");
        un.text = None;
        un.event = Some(crate::transport::MessageEventInfo {
            kind: "unsend".into(),
            target_guid: "BOT-MSG2".into(),
            added: Vec::new(),
            removed: Vec::new(),
        });
        un.reply_guid = Some("BOT-MSG2".into());
        assert_eq!(
            g.decide_at(&un, expired),
            Engagement::Engage,
            "an unsend of a bot message must engage"
        );

        // An edit of *someone else's* message engages too — the change
        // itself is the signal, no wake word needed (e.g. you fixing a typo
        // in your own message).
        let mut g = gate(&["cider"]);
        let mut other = msg(3, true, "minor typo fix");
        other.event = Some(crate::transport::MessageEventInfo {
            kind: "edit".into(),
            target_guid: "SOMEONE-ELSES-GUID".into(),
            added: Vec::new(),
            removed: Vec::new(),
        });
        other.reply_guid = Some("SOMEONE-ELSES-GUID".into());
        assert_eq!(
            g.decide_at(&other, t0),
            Engagement::Engage,
            "an edit of a non-bot message must engage too"
        );
    }
}
