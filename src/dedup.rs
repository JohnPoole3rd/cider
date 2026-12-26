//! Cross-restart message dedup: have I seen this message before?
//!
//! APNs can redeliver the same push (e.g. after a reconnect), and when the
//! device re-registers Apple re-delivers recent chat history — so without
//! memory the bot re-replies to the whole backlog on every restart. The seen
//! guids persist in the state dir (`seen-guids.json`), surviving restarts, so
//! a replayed message is skipped even if the daemon came back up in between.
//!
//! Bounded: at most [`MAX_GUIDS`] guids are kept; past that the set starts
//! over (a stale redelivery that old is a rare edge case).

use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// How many guids to remember before starting over. A ~20-person group does
/// at most a few hundred messages a day, so 10k is ~a month of headroom.
const MAX_GUIDS: usize = 10_000;

/// The on-disk shape: a bare list of lowercased guids.
#[derive(Serialize, Deserialize, Default)]
struct SeenFile {
    guids: Vec<String>,
}

/// A persisted set of seen message guids. [`SeenStore::mark`] returns `true`
/// when the guid is new (and persists the addition) and `false` when it was
/// already seen — the dedup decision.
pub struct SeenStore {
    path: PathBuf,
    guids: HashSet<String>,
}

impl SeenStore {
    /// Load from `path` if it exists (a missing or unreadable file simply
    /// starts empty — worst case a backlog gets re-replied once).
    pub fn persistent(path: PathBuf) -> Self {
        let guids: HashSet<String> = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<SeenFile>(&text).ok())
            .map(|f| f.guids.into_iter().collect())
            .unwrap_or_default();
        if !guids.is_empty() {
            log::debug!("loaded {} seen guids from {}", guids.len(), path.display());
        }
        Self { path, guids }
    }

    /// Record a guid. `true` = new (persisted), `false` = duplicate.
    pub fn mark(&mut self, guid: &str) -> bool {
        let key = guid.to_lowercase();
        if self.guids.contains(&key) {
            return false;
        }
        // Keep the set bounded: start over past the cap.
        if self.guids.len() >= MAX_GUIDS {
            self.guids.clear();
        }
        self.guids.insert(key);
        if let Err(e) = self.save() {
            log::warn!("could not persist seen guids: {e:#}");
        }
        true
    }

    fn save(&self) -> Result<()> {
        let mut guids: Vec<String> = self.guids.iter().cloned().collect();
        guids.sort();
        let file = SeenFile { guids };
        let text = serde_json::to_string(&file).context("serializing seen guids")?;
        fs::write(&self.path, text).with_context(|| format!("writing {}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cider-dedup-{}-{}", name, uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir.join("seen-guids.json")
    }

    /// New guids are marked new; the same guid (any casing) is a duplicate.
    #[test]
    fn mark_detects_duplicates_case_insensitively() {
        let path = temp_path("dup");
        let mut store = SeenStore::persistent(path.clone());
        assert!(store.mark("GUID-ONE"), "first sight is new");
        assert!(!store.mark("guid-one"), "same guid, different casing, is a duplicate");
        assert!(store.mark("GUID-TWO"), "a different guid is new");
        let _ = fs::remove_file(&path);
    }

    /// The seen set survives a restart: a fresh store loaded from the same
    /// path remembers what the previous one marked.
    #[test]
    fn seen_guids_persist_across_restarts() {
        let path = temp_path("persist");
        {
            let mut store = SeenStore::persistent(path.clone());
            store.mark("AAA");
            store.mark("BBB");
        }
        let mut store = SeenStore::persistent(path.clone());
        assert!(!store.mark("aaa"), "reloaded store must remember (lowercased)");
        assert!(!store.mark("BBB"), "reloaded store must remember");
        assert!(store.mark("CCC"), "unseen guid is still new");
        let _ = fs::remove_file(&path);
    }

    /// A missing or corrupt file starts empty rather than failing.
    #[test]
    fn missing_or_corrupt_file_starts_empty() {
        let path = temp_path("empty");
        let mut store = SeenStore::persistent(path.clone());
        assert!(store.mark("X"), "no file -> everything is new");
        fs::write(&path, "not json{{{{").unwrap();
        let mut store = SeenStore::persistent(path.clone());
        assert!(store.mark("Y"), "corrupt file -> start over, no panic");
        let _ = fs::remove_file(&path);
    }
}
