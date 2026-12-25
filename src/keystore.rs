//! Persistent software keystore for rustpush's device-key material.
//!
//! rustpush keeps its RSA/EC/AES key material (IDS identity storage keys, the
//! APS activation keypair, ...) in a `keystore` global that **must** be
//! initialized before any key operation — otherwise `keystore()` panics with
//! "GLOBAL not initialized". The first cider run that gets past 2FA would hit
//! this at APNs activation (`RsaKey::overwrite`), so this module installs a
//! plist-backed [`SoftwareKeystore`] under the state dir (the same approach
//! Rustpush-Matrix uses), letting keys — and thus the device identity derived
//! from them — survive restarts.

use std::path::Path;

use anyhow::{Context, Result};
use keystore::{
    software::{NoEncryptor, SoftwareKeystore, SoftwareKeystoreState},
    init_keystore,
};

/// Install the global keystore, persisting to `<state_dir>/keystore.plist`.
///
/// Loads any existing keystore first, so keys stay stable across restarts (a
/// fresh keystore would mint fresh storage keys and orphan the persisted IDS
/// identity that was encrypted with the old ones). Call this **before** any
/// rustpush key operation — i.e. before `ImessageTransport::connect`.
pub fn init(state_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("state dir {}", state_dir.display()))?;
    let path = state_dir.join("keystore.plist");

    let state = if path.exists() {
        plist::from_file::<_, SoftwareKeystoreState>(&path)
            .with_context(|| format!("loading keystore {}", path.display()))?
    } else {
        SoftwareKeystoreState::default()
    };

    let save_path = path.clone();
    init_keystore(SoftwareKeystore {
        state: std::sync::RwLock::new(state),
        update_state: Box::new(move |s: &SoftwareKeystoreState| {
            // Best-effort: a failed write only costs key stability on the next
            // restart, it must not kill the daemon mid-sign-in.
            let mut buf: Vec<u8> = Vec::new();
            match plist::to_writer_binary(&mut buf, s) {
                Ok(()) => {
                    if let Err(e) = std::fs::write(&save_path, buf) {
                        log::warn!("failed to persist keystore: {e}");
                    }
                }
                Err(e) => log::warn!("failed to serialize keystore: {e}"),
            }
        }),
        encryptor: NoEncryptor,
    });

    // The keystore holds private key material — owner-only, like the rest of
    // the state dir (which is created 0700 by the transport).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }

    log::debug!("keystore initialized at {}", path.display());
    Ok(())
}
