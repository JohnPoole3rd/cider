//! `OSConfig` implementation: presents the Linux sidecar to Apple as a specific
//! Mac model, using the fabricated hardware identity.
//!
//! This is the single place where "what device am I?" is decided. Every value is
//! derived from [`HardwareIdentity`] so the identity stays self-consistent across
//! activation, GSA sign-in, and IDS registration. Tune the version constants to
//! match the macOS era you're impersonating.

use std::collections::HashMap;

use omnisette::LoginClientInfo;
use plist::{Dictionary, Value};
use rustpush::{ActivationInfo, DebugMeta, OSConfig, PushError, RegisterMeta};

use crate::identity::HardwareIdentity;

/// macOS version knobs. A 2019-era MacBook Pro plausibly runs macOS 14 (Sonoma);
/// bump these if you impersonate a newer model. They flow into the activation
/// record, the MME client-info blob, and the GSA hardware headers.
const OS_VERSION: &str = "14.0";
const BUILD_VERSION: &str = "23A344";
const SOFTWARE_VERSION: &str = "14.0";
/// IDS protocol version (4 is what current Messages clients negotiate).
const PROTOCOL_VERSION: u32 = 4;

/// Platform claim for the auth/MME layers: a *current* Mac. Every anisette-v3
/// server cider uses declares a Mac environment at `/v3/client_info`, and
/// Apple's GSA provenance check refuses a sign-in (`-29004`/`-80045`) when the
/// claimed platform differs from the anisette's — and answers the legacy
/// `Mac OS X;10.x` form with an HTML error page at the password/2FA steps. So
/// we claim a modern Mac (`macOS;14.x`, not `Mac OS X;10.x`) with the
/// Apple-standard `com.apple.akd` service token (never `com.apple.dt.Xcode`,
/// which makes the edge answer 503 HTML). The model comes from the fabricated
/// hardware identity, so activation, GSA, and IDS all tell one coherent story.

pub struct MacBotConfig {
    identity: HardwareIdentity,
    device_name: String,
}

impl MacBotConfig {
    pub fn new(identity: HardwareIdentity, device_name: String) -> Self {
        Self { identity, device_name }
    }

    fn model(&self) -> &str {
        &self.identity.product_type
    }

    /// The platform segment of the client-info blob: `macOS;<version>;<build>`,
    /// built from the same OS constants as the activation record so every layer
    /// (activation, GSA, IDS) tells one coherent story. Modern `macOS` naming,
    /// not the legacy `Mac OS X;10.x` form that makes Apple's edge answer with
    /// an HTML error page at the password/2FA steps.
    fn platform_claim() -> String {
        format!("macOS;{};{}", OS_VERSION, BUILD_VERSION)
    }

    /// The `LoginClientInfo` used for GSA/anisette sign-in: which Messages client
    /// we present to Apple's auth services. The model + platform are a *current*
    /// Mac (model from the fabricated hardware identity), matching the Mac
    /// environment the anisette-v3 servers declare, so Apple's provenance check
    /// passes. The service token (third group) stays Apple-standard — never
    /// `com.apple.dt.Xcode`, which makes the edge answer 503 HTML.
    pub fn login_client_info(&self) -> LoginClientInfo {
        let model = self.model();
        let platform = Self::platform_claim();
        LoginClientInfo {
            ak_context_type: "imessage".to_string(),
            client_app_name: "Messages".to_string(),
            client_bundle_id: "com.apple.MobileSMS".to_string(),
            mme_client_info: format!(
                "<{model}> <{platform}> <com.apple.madrid/2.0 (com.apple.madrid/2.0)>"
            ),
            mme_client_info_akd: format!(
                "<{model}> <{platform}> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
            ),
            // A current akd/CFNetwork user-agent (Darwin/23.x = macOS 14). The
            // provenance check keys on the client-info platform, not the UA, but
            // a stale fixed Darwin version against a current client-info has
            // itself been a refusal trigger — keep the UA modern.
            akd_user_agent: "akd/1.0 CFNetwork/1494.0.7 Darwin/23.4.0".to_string(),
            browser_user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Safari/605.1.15".to_string(),
            // X-Mme-Device-Id is intentionally NOT set here: the anisette layer
            // sets it to the machine's own device-id (derived from the
            // keychain identifier) in both the provisioning requests and the
            // GSA headers. Adding a second, different value here would make
            // Apple's environment check see two conflicting device-ids.
            hardware_headers: HashMap::new(),
            push_token: None,
            update_account_bundle_id: format!(
                "<{model}> <{platform}> <com.apple.AppleAccount/1.0 (com.apple.preferences.Accounts/1.0)>"
            ),
        }
    }
}

#[async_trait::async_trait]
impl OSConfig for MacBotConfig {
    /// The device-activation record sent to `albert.apple.com`. `csr` is the PEM
    /// device certificate request generated by `activate()`.
    fn build_activation_info(&self, csr: Vec<u8>) -> ActivationInfo {
        ActivationInfo {
            // Random per-activation; Apple just needs it present + well-formed.
            activation_randomness: uuid::Uuid::new_v4().to_string().replace('-', ""),
            activation_state: "Activated",
            build_version: BUILD_VERSION.to_string(),
            device_cert_request: plist::Data::from(csr),
            device_class: "Mac".to_string(),
            product_type: self.model().to_string(),
            product_version: OS_VERSION.to_string(),
            serial_number: self.identity.serial.clone(),
            unique_device_id: self.identity.udid.clone(),
        }
    }

    /// The `device=` query param on the activation URL — the product type.
    fn get_activation_device(&self) -> String {
        self.model().to_string()
    }

    /// NAC / NAS validation data for the `X-Mme-Nas-Qualify` header. With the
    /// `macos-validation-data` feature this is real attestation data from
    /// open-absinthe; on the `remote-anisette-v3` path the anisette server owns
    /// provisioning, so we supply a plausible, stable blob derived from the
    /// identity. (Tune if Apple starts rejecting the qualify header.)
    async fn generate_validation_data(&self) -> Result<Vec<u8>, PushError> {
        Ok(self.identity.udid.as_bytes().to_vec())
    }

    fn get_protocol_version(&self) -> u32 {
        PROTOCOL_VERSION
    }

    /// Registration metadata: which hardware + software we're registering as.
    fn get_register_meta(&self) -> RegisterMeta {
        RegisterMeta {
            hardware_version: self.model().to_string(),
            os_version: OS_VERSION.to_string(),
            software_version: SOFTWARE_VERSION.to_string(),
        }
    }

    /// User-Agent for generic Apple service calls. `item` is the service token,
    /// e.g. "ApplePushService/4.0". Claims the current Mac platform.
    fn get_normal_ua(&self, item: &str) -> String {
        format!("{} macOS/{} ({})", item, OS_VERSION, self.model())
    }

    /// `X-MMe-Client-Info`: identifies the client to Apple's MME/IDS services.
    /// `for_item` is the service, e.g. "com.apple.AuthKit/1 (com.apple.akd/1.0)".
    /// The exact blob shape is a tunable — match what a real Messages client sends
    /// in observed traffic if Apple becomes strict.
    fn get_mme_clientinfo(&self, for_item: &str) -> String {
        // Current-Mac platform claim (model from the hardware identity, modern
        // `macOS` naming) so the MME/IDS layer tells the same platform story as
        // the GSA/anisette login.
        format!("<{}> <{}> <{}>", self.model(), Self::platform_claim(), for_item)
    }

    /// Version User-Agent for IDS/GSA calls. Claims the current Mac platform.
    fn get_version_ua(&self) -> String {
        format!("Messages {} macOS/{} ({})", SOFTWARE_VERSION, OS_VERSION, self.model())
    }

    /// The friendly device name Apple shows ("iMessage from <this>").
    fn get_device_name(&self) -> String {
        self.device_name.clone()
    }

    /// Device UUID (UDID) — used for GSA + registration.
    fn get_device_uuid(&self) -> String {
        self.identity.udid.clone()
    }

    /// Private device data sent during registration. Keep it plausible and
    /// derived from the identity; Apple uses it for device fingerprinting.
    fn get_private_data(&self) -> Dictionary {
        let mut d = Dictionary::new();
        d.insert("MachineName".into(), Value::String(self.device_name.clone()));
        d.insert("Model".into(), Value::String(self.model().to_string()));
        d.insert("SerialNumber".into(), Value::String(self.identity.serial.clone()));
        d.insert("MLB".into(), Value::String(self.identity.mlb.clone()));
        d.insert("BoardId".into(), Value::String(self.identity.board_id.clone()));
        d.insert("ROM".into(), Value::String(self.identity.mac_rom.clone()));
        d
    }

    /// Debug metadata (less critical, but must be self-consistent).
    fn get_debug_meta(&self) -> DebugMeta {
        DebugMeta {
            user_version: format!("Messages {}", SOFTWARE_VERSION),
            hardware_version: self.model().to_string(),
            serial_number: self.identity.serial.clone(),
        }
    }

    /// GSA sign-in endpoint (also returns the IDS/MME delegate tokens).
    fn get_login_url(&self) -> &'static str {
        "https://idmsa.apple.com/appleauth/auth/signin"
    }

    fn get_serial_number(&self) -> String {
        self.identity.serial.clone()
    }

    /// Hardware headers attached to GSA (Apple ID) auth requests.
    fn get_gsa_hardware_headers(&self) -> HashMap<String, String> {
        let mut m = HashMap::new();
        m.insert("X-Mme-Device-Id".into(), self.identity.udid_lower());
        m.insert("X-Apple-Tz".into(), "-0500".into()); // US Eastern; tune to taste
        m.insert("X-Apple-Store-Front".into(), "143441-2,29".into()); // US App Store
        m.insert("X-Mme-Supports-Video".into(), "true".into());
        m
    }

    /// AOSKit (GSA) client version string.
    fn get_aoskit_version(&self) -> String {
        "com.apple.gs.xcode.auth/16153.1.0.1a21".to_string()
    }

    /// UDID (mixed case, as Apple's device records store it).
    fn get_udid(&self) -> String {
        self.identity.udid.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnisette::{AnisetteClient, DefaultAnisetteProvider};

    /// Non-interactive smoke test for the core sign-in fix: cider's Mac
    /// `login_client_info()` must provision a valid anisette machine-id (ADI)
    /// against a live anisette-v3 server. Anisette provisioning needs no Apple
    /// credentials, so this runs without a TTY / without signing in. It asserts
    /// (a) the identity we present claims a current Mac platform, and (b) the
    /// provisioned headers carry the two fields Apple's environment/provenance
    /// check keys on — the device-id and the machine-id (`X-Apple-I-MD-M`).
    ///
    /// Run with: `cargo test mac_identity_provisions` (needs network).
    #[tokio::test]
    async fn mac_identity_provisions_anisette_machine_id() {
        // Fabricate a stable test identity and the config that presents it.
        let identity = HardwareIdentity::generate(None, Some("cider-anisette-test"));
        let config = MacBotConfig::new(identity, "Cider Test".to_string());
        let login_info = config.login_client_info();

        // (a) The platform claim must be a current Mac (matches the anisette
        //     servers' Mac environment), not a legacy `Mac OS X;10.x` string.
        for field in [
            &login_info.mme_client_info,
            &login_info.mme_client_info_akd,
            &login_info.update_account_bundle_id,
        ] {
            assert!(
                field.contains("macOS;"),
                "client-info should claim a modern macOS platform, got: {field}"
            );
            assert!(
                !field.contains("Mac OS X;10"),
                "client-info should not use the legacy Mac OS X;10.x form, got: {field}"
            );
        }

        // (b) Provision against a live anisette-v3 server into a throwaway state
        //     dir (never the daemon's real anisette cache). Apple randomly
        //     refuses some freshly-minted machines (`-29003`/`-29004`
        //     "environment mismatch"), so — mirroring the daemon's retry loop —
        //     re-provision a fresh machine until one sticks, rather than failing
        //     on the first transient refusal.
        let state_dir = std::env::temp_dir().join(format!(
            "cider-anisette-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).expect("create temp anisette state dir");

        let mut headers = None;
        let mut last_err = String::new();
        for attempt in 1..=8u32 {
            // Fresh machine per attempt: wipe the cached ADI so the provider
            // re-provisions from scratch (what the daemon does between retries).
            let _ = std::fs::remove_file(state_dir.join("state.plist"));
            let mut anisette = AnisetteClient::new(DefaultAnisetteProvider::new(
                "https://ani.sidestore.io".to_string(),
                login_info.clone(),
                state_dir.clone(),
            ));
            match anisette.get_headers().await {
                Ok(h) => {
                    headers = Some(h.clone());
                    break;
                }
                Err(e) => {
                    last_err = e.to_string();
                    log::info!("anisette attempt {attempt} refused ({last_err}); retrying");
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            }
        }
        let _ = std::fs::remove_dir_all(&state_dir);

        let headers = headers.unwrap_or_else(|| {
            panic!("anisette provisioning failed after 8 attempts (last: {last_err})")
        });

        // The provisioned machine must carry a device-id and a machine-id.
        let device_id = headers
            .get("X-Mme-Device-Id")
            .expect("missing X-Mme-Device-Id header");
        let machine_id = headers
            .get("X-Apple-I-MD-M")
            .expect("missing X-Apple-I-MD-M (machine-id) header");
        assert!(!device_id.is_empty(), "device-id should be non-empty");
        assert!(!machine_id.is_empty(), "machine-id should be non-empty");

        log::info!(
            "anisette provisioning OK: device-id={device_id}, machine-id={}…",
            &machine_id[..machine_id.len().min(12)]
        );
    }
}