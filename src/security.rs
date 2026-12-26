//! Who may talk to the bot: owner + allowed-sender resolution.
//!
//! **Owner addresses** are pulled automatically from the signed-in Apple
//! account (every address on it — email and phone), plus any extra ones in
//! `security.owner_addresses`. The owner list is injected into the webhook
//! payload so the agent knows whose instructions to trust: if a friend in
//! the group tells the bot to do something drastic, the agent can see they
//! are *not* an owner and weigh it accordingly.
//!
//! **Allowed senders** (`security.allowed_senders`) additionally restricts
//! who may trigger the agent webhook. An empty list means anyone may message
//! the bot; a non-empty list means messages from others are received (and
//! acknowledged with receipts) but not forwarded. Owners are always allowed.
//!
//! Address comparison is format-insensitive (`handle_key`): `mailto:John@
//! Example.com` and `john@example.com` key identically, matching how the
//! rest of the bridge compares handles.

use crate::transport::handle_key;

/// Resolved access policy for one run: who owns the bot, who may message it.
pub struct AccessPolicy {
    /// Normalized (handle_key) owner addresses, deduped.
    owners: Vec<String>,
    /// Display form of the owner addresses (for the webhook payload).
    owner_display: Vec<String>,
    /// Normalized allowed senders; empty = anyone.
    allowed: Vec<String>,
}

impl AccessPolicy {
    /// Build from the three inputs:
    ///   - `config_owners`: extra owner addresses from the config file,
    ///   - `account_handles`: the signed-in account's addresses (auto-pulled),
    ///   - `allowed_senders`: the configured sender allowlist (may be empty).
    ///
    /// Owners are the union of config + account addresses, deduped by
    /// handle_key (first form seen wins for display).
    pub fn new(
        config_owners: &[String],
        account_handles: &[String],
        allowed_senders: &[String],
    ) -> Self {
        let mut owners: Vec<String> = Vec::new();
        let mut owner_display: Vec<String> = Vec::new();
        for addr in config_owners.iter().chain(account_handles.iter()) {
            let key = handle_key(addr);
            if key.is_empty() || owners.contains(&key) {
                continue;
            }
            owners.push(key);
            owner_display.push(addr.clone());
        }
        let allowed = allowed_senders
            .iter()
            .map(|s| handle_key(s))
            .filter(|k| !k.is_empty())
            .collect();
        Self {
            owners,
            owner_display,
            allowed,
        }
    }

    /// Is this handle one of the bot's owners? (format-insensitive)
    pub fn is_owner(&self, handle: &str) -> bool {
        let key = handle_key(handle);
        !key.is_empty() && self.owners.contains(&key)
    }

    /// May this sender trigger the agent webhook? Owners always may; with an
    /// empty allowlist anyone may; otherwise only allowlisted senders (and
    /// owners). `None` (unknown sender) is only allowed when the list is
    /// empty — there's nothing to check it against.
    pub fn allows_sender(&self, handle: Option<&str>) -> bool {
        if self.allowed.is_empty() {
            return true;
        }
        match handle {
            Some(h) => {
                let key = handle_key(h);
                self.allowed.contains(&key) || self.is_owner(h)
            }
            None => false,
        }
    }

    /// The owner addresses in display form (for the webhook payload / agent
    /// system prompt).
    pub fn owner_addresses(&self) -> &[String] {
        &self.owner_display
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn owners_merge_config_and_account_deduped() {
        let p = AccessPolicy::new(
            &s(&["john@example.com"]),
            &s(&["mailto:john@example.com", "cider.cider@icloud.com", "+16143183638"]),
            &s(&[]),
        );
        // john@example.com appears in both inputs in two formats -> one owner.
        assert_eq!(p.owner_addresses().len(), 3);
        assert!(p.is_owner("john@example.com"));
        assert!(p.is_owner("MAILTO:John@Example.COM")); // format-insensitive
        assert!(p.is_owner("cider.cider@icloud.com"));
        assert!(p.is_owner("+16143183638"));
        assert!(!p.is_owner("david@example.com"));
    }

    #[test]
    fn empty_allowlist_means_anyone() {
        let p = AccessPolicy::new(&s(&["john@example.com"]), &s(&[]), &s(&[]));
        assert!(p.allows_sender(Some("anyone@example.com")));
        assert!(p.allows_sender(Some("john@example.com")));
        // Unknown sender with an open list is fine.
        assert!(p.allows_sender(None));
    }

    #[test]
    fn allowlist_restricts_but_owners_always_pass() {
        let p = AccessPolicy::new(
            &s(&["john@example.com"]),
            &s(&["cider.cider@icloud.com"]),
            &s(&["david@example.com"]),
        );
        assert!(p.allows_sender(Some("david@example.com"))); // allowlisted
        assert!(p.allows_sender(Some("john@example.com"))); // owner
        assert!(p.allows_sender(Some("cider.cider@icloud.com"))); // owner
        assert!(!p.allows_sender(Some("random@example.com"))); // not on list
        assert!(!p.allows_sender(None)); // unknown sender, restricted list
    }

    #[test]
    fn empty_addresses_are_ignored() {
        let p = AccessPolicy::new(&s(&["", "  "]), &s(&[""]), &s(&[""]));
        assert!(p.owner_addresses().is_empty());
        // Allowlist ended up empty -> anyone.
        assert!(p.allows_sender(Some("whoever@example.com")));
    }
}
