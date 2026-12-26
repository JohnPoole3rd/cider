//! Who may talk to the bot: owner + allowed-sender resolution.
//!
//! **Owner addresses** are pulled automatically from the signed-in Apple
//! account (every address on it — email and phone), plus any extra ones in
//! `security.owner_addresses`. The owner list is injected into the webhook
//! payload so the agent knows whose instructions to trust: if a friend in
//! the group tells the bot to do something drastic, the agent can see they
//! are *not* an owner and weigh it accordingly.
//!
//! **Allowed senders** (`security.allowed_senders`) restrict who may trigger
//! the agent webhook. By default the restriction is *on*
//! (`require_allowed_senders: true`): only the listed senders — plus owners,
//! who are always allowed — are forwarded, and messages from anyone else are
//! received (and acknowledged with receipts) but not forwarded. Setting
//! `require_allowed_senders: false` opens the bot to anyone regardless of the
//! list.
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
    /// Normalized allowed senders (consulted only when the restriction is on).
    allowed: Vec<String>,
    /// Whether `allowed_senders` is enforced. True (default): only listed
    /// senders and owners trigger the webhook. False: anyone does.
    require_allowed_senders: bool,
}

impl AccessPolicy {
    /// Build from the four inputs:
    ///   - `config_owners`: extra owner addresses from the config file,
    ///   - `account_handles`: the signed-in account's addresses (auto-pulled),
    ///   - `allowed_senders`: the configured sender allowlist,
    ///   - `require_allowed_senders`: enforce the allowlist (true, default) or
    ///     let anyone message the bot (false).
    ///
    /// Owners are the union of config + account addresses, deduped by
    /// handle_key (first form seen wins for display).
    pub fn new(
        config_owners: &[String],
        account_handles: &[String],
        allowed_senders: &[String],
        require_allowed_senders: bool,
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
            require_allowed_senders,
        }
    }

    /// Is this handle one of the bot's owners? (format-insensitive)
    pub fn is_owner(&self, handle: &str) -> bool {
        let key = handle_key(handle);
        !key.is_empty() && self.owners.contains(&key)
    }

    /// May this sender trigger the agent webhook? With the restriction on
    /// (the default), only allowlisted senders and owners pass; with it off,
    /// anyone does. `None` (unknown sender) is only allowed when the
    /// restriction is off — there's nothing to check it against.
    pub fn allows_sender(&self, handle: Option<&str>) -> bool {
        if !self.require_allowed_senders {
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
            true,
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
    fn restriction_on_allows_listed_and_owners_only() {
        let p = AccessPolicy::new(
            &s(&["john@example.com"]),
            &s(&["cider.cider@icloud.com"]),
            &s(&["david@example.com"]),
            true,
        );
        assert!(p.allows_sender(Some("david@example.com"))); // allowlisted
        assert!(p.allows_sender(Some("john@example.com"))); // owner
        assert!(p.allows_sender(Some("cider.cider@icloud.com"))); // owner
        assert!(!p.allows_sender(Some("random@example.com"))); // not on list
        assert!(!p.allows_sender(None)); // unknown sender, restriction on
    }

    #[test]
    fn restriction_off_opens_to_anyone() {
        let p = AccessPolicy::new(
            &s(&["john@example.com"]),
            &s(&[]),
            &s(&[]),
            false,
        );
        assert!(p.allows_sender(Some("anyone@example.com")));
        assert!(p.allows_sender(Some("john@example.com")));
        // Unknown sender is fine when the restriction is off.
        assert!(p.allows_sender(None));
    }

    #[test]
    fn default_empty_allowlist_means_owners_only() {
        // The out-of-the-box default: restriction on, no senders listed ->
        // only the (auto-pulled) owners trigger the bot.
        let p = AccessPolicy::new(&s(&["john@example.com"]), &s(&[]), &s(&[]), true);
        assert!(p.allows_sender(Some("john@example.com"))); // owner still passes
        assert!(!p.allows_sender(Some("anyone@example.com"))); // nobody else
        assert!(!p.allows_sender(None));
    }

    #[test]
    fn empty_addresses_are_ignored() {
        let p = AccessPolicy::new(&s(&["", "  "]), &s(&[""]), &s(&[""]), true);
        assert!(p.owner_addresses().is_empty());
        // With no owners and the restriction on, a random sender is not allowed.
        assert!(!p.allows_sender(Some("whoever@example.com")));
    }
}
