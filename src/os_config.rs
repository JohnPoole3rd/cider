//! `OSConfig` implementation: presents the Linux sidecar to Apple as a specific
//! Mac model, using the fabricated hardware identity.
//!
//! This is the single place where "what device am I?" is decided. Every value is
//! derived from [`HardwareIdentity`] so the identity stays self-consistent across
//! activation, GSA sign-in, and IDS registration. Tune the version constants to
//! match the macOS era you're impersonating.

use std::collections::HashMap;

use omnisette::LoginClientInfo;
use open_absinthe::nac::{HardwareConfig, ValidationCtx};
use plist::{Data, Dictionary, Value};
use rustpush::{
    get_bag, plist_to_buf, ActivationInfo, DebugMeta, IDS_BAG, OSConfig, PushError,
    RegisterMeta, REQWEST,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::identity::HardwareIdentity;

/// macOS version knobs. Set to the environment the in-process ClearADI
/// provisioner (and hence the anisette machine-id) is provisioned under, so
/// the client-info, NAC hardware attestation, and activation record all tell
/// one coherent story that GSA's provenance check accepts. Bump these
/// (together with `product_type` in the hardware identity) if you impersonate
/// a different Mac era. They flow into the activation record, the MME
/// client-info blob, and the GSA hardware headers.
///
/// Set to the macOS 15 Sequoia era — a current, widely-deployed release. The
/// `Mac OS X;10.12.6` (Sierra, 2017) claim this replaces was anachronistic for
/// a late-2026 sign-in and, paired with the pre-rebrand `Mac OS X;` naming,
/// read as a stale environment to GSA's provenance check (a deterministic
/// `-29004` refusal trigger on top of the random new-identity wave). The
/// modern `macOS;` naming matches what verified clients present (imsg,
/// SideStore's anisette-v3 server).
const OS_VERSION: &str = "15.5";
const BUILD_VERSION: &str = "24F74";
const SOFTWARE_VERSION: &str = "15.5";
/// IDS protocol version for the `x-protocol-version` header on IDS calls
/// (`id-authenticate-ds-id`, `id-register`, …). Current Messages clients
/// negotiate a 4-digit value here (BlueBubbles 1640 end-to-end; imsg 1630;
/// zerotistic 1660) — NOT the `4` that appears as the *MME delegate*
/// `protocol-version` inside the signin/v2 delegate body. Conflating the two
/// makes authenticateDS reject the request with a deterministic 5008.
const PROTOCOL_VERSION: u32 = 1640;

/// Platform claim for the auth/MME layers: match the Mac environment the
/// in-process ClearADI provisioner provisions under. Apple's GSA provenance
/// check refuses a sign-in (`-29004`/`-80045`) when the claimed platform
/// differs from the anisette's — and ClearADI provisions the ADI under the
/// very same `login_client_info()` it presents, so the two always agree. We
/// claim `macOS;15.5;24F74` on a MacBookPro13,3 (model from the fabricated
/// hardware identity, platform from the OS constants) with the Apple-standard
/// `com.apple.akd` service token (never `com.apple.dt.Xcode`, which makes the
/// edge answer 503 HTML). Activation, GSA, and IDS then all tell one coherent
/// story.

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
    /// (activation, GSA, IDS) tells one coherent story. Uses the modern
    /// `macOS;` naming (`macOS;15.5;24F74`) that current Apple clients present —
    /// GSA's provenance check cross-references this against the ADI (which
    /// ClearADI provisions under this very claim) and refuses a mismatched or
    /// stale platform with `-29004`.
    fn platform_claim() -> String {
        format!("macOS;{};{}", OS_VERSION, BUILD_VERSION)
    }

    /// The `LoginClientInfo` used for GSA/anisette sign-in: which client we
    /// present to Apple's auth services. We claim the *Apple-ID-settings* client
    /// (AppleIDSettings / com.apple.systempreferences.AppleIDSettings), matching
    /// the known-functional OpenBubbles/rustpush GSA config — the
    /// `gsa.apple.com/auth/*` 2FA endpoints expect that identity rather than the
    /// Messages app. The model + platform are a *current* Mac (model from the
    /// fabricated hardware identity), and this exact claim is also what the
    /// in-process ClearADI provisioner provisions the ADI under, so Apple's
    /// provenance check passes without needing a Mac. The service token (third
    /// group) stays Apple-standard — never `com.apple.dt.Xcode`, which makes
    /// the edge answer 503 HTML.
    pub fn login_client_info(&self) -> LoginClientInfo {
        let model = self.model();
        let platform = Self::platform_claim();
        LoginClientInfo {
            // GSA sign-in presents the `akd` client identity — the environment
            // the in-process ClearADI provisioner provisions under
            // (`<MacBookPro13,3> <macOS;15.5;24F74> <com.apple.AuthKit/1
            // (com.apple.akd/1.0)>` + the akd/CFNetwork UA). The ADI ClearADI
            // mints encodes this akd environment, so BOTH the grandslam lookup
            // and the ADI provisioning request must claim it. Presenting one app
            // to provisioning (akd) and a different one to grandslam
            // (AppleIDSettings) is exactly the crossed environment GSA rejects
            // with -29004 "environment mismatch". iMessage-specific registration
            // (madrid) still happens later via get_register_meta /
            // get_mme_clientinfo, so this only shapes the auth/sign-in layer.
            ak_context_type: "icloud".to_string(),
            client_app_name: "akd".to_string(),
            client_bundle_id: "com.apple.akd".to_string(),
            mme_client_info: format!(
                "<{model}> <{platform}> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
            ),
            mme_client_info_akd: format!(
                "<{model}> <{platform}> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
            ),
            // akd/CFNetwork user-agent matching the claimed OS era (Darwin/24.5
            // = macOS 15 Sequoia), consistent with the client-info platform and
            // the UA the anisette servers declare at `/v3/client_info`. A Darwin
            // version from a different era than the client-info has itself been
            // a refusal trigger, so keep the two in step.
            akd_user_agent: "akd/1.0 CFNetwork/3860.40.345 Darwin/24.5.0".to_string(),
            // Browser-style UA for the /auth/* 2FA header set; matches the
            // observed Apple traffic (static Mac UA, no Safari/Version token).
            browser_user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)".to_string(),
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

    /// Map the fabricated [`HardwareIdentity`] onto the NAC [`HardwareConfig`]
    /// that `open-absinthe` attests. The `_enc` (obfuscated-IOKit) fields are
    /// left empty on purpose: `ValidationCtx::new` derives them from the
    /// plaintext counterparts via the XNU kernel-encryption routine (the
    /// `has_xnu_encrypt` path), so we only supply the plaintext identity here.
    fn hardware_config(&self) -> Result<HardwareConfig, PushError> {
        let mac = parse_mac_bytes(&self.identity.mac_rom)?;
        Ok(HardwareConfig {
            product_name: self.identity.product_type.clone(),
            io_mac_address: mac,
            platform_serial_number: self.identity.serial.clone(),
            platform_uuid: self.identity.udid.clone(),
            root_disk_uuid: fabricate_root_disk_uuid(&self.identity),
            board_id: self.identity.board_id.clone(),
            os_build_num: BUILD_VERSION.to_string(),
            platform_serial_number_enc: vec![],
            platform_uuid_enc: vec![],
            root_disk_uuid_enc: vec![],
            rom: mac.to_vec(),
            rom_enc: vec![],
            mlb: self.identity.mlb.clone(),
            mlb_enc: vec![],
        })
    }
}

#[async_trait::async_trait]
impl OSConfig for MacBotConfig {
    /// The device-activation record sent to `albert.apple.com`. `csr` is the PEM
    /// device certificate request generated by `activate()`.
    fn build_activation_info(&self, csr: Vec<u8>) -> ActivationInfo {
        ActivationInfo {
            // Random per-activation; Apple just needs it present + well-formed.
            // Reference (macos.rs) uses the uppercase dashed UUID form.
            activation_randomness: uuid::Uuid::new_v4().to_string().to_uppercase(),
            // "Unactivated" is the state a device is in when it's being
            // activated — matches rustpush's MacOSConfig reference.
            activation_state: "Unactivated",
            build_version: BUILD_VERSION.to_string(),
            device_cert_request: plist::Data::from(csr),
            // Platform class, not the raw product id — matches the reference.
            device_class: "MacOS".to_string(),
            product_type: self.model().to_string(),
            product_version: OS_VERSION.to_string(),
            serial_number: self.identity.serial.clone(),
            // Reference uppercases the UDID here (matches the "u" field in
            // get_private_data); keep the activation record consistent.
            unique_device_id: self.identity.udid.to_uppercase(),
        }
    }

    /// The `device=` query param on the activation URL — the device *platform*
    /// class ("MacOS"), not the specific product type. Apple's deviceActivation
    /// endpoint keys off this param to route the activation; a raw product id
    /// like "MacBookPro13,3" there is unrecognized and earns a "Device Unknown"
    /// error page. The specific model still travels in the activation payload's
    /// ProductType field.
    fn get_activation_device(&self) -> String {
        "MacOS".to_string()
    }

    /// NAC / NAS validation data for the `X-Mme-Nas-Qualify` header: a real,
    /// signed Absinthe attestation blob (the v7 / 597-byte layout MME v2
    /// expects), minted fresh per call via the three-step NAC handshake:
    ///   1. fetch Apple's validation cert chain,
    ///   2. `ValidationCtx::new` → session-info-request (NACInit),
    ///   3. POST it to `id-initialize-validation`, feed the session-info
    ///      response back in (key establishment), then `sign`.
    /// The blob embeds the hardware block + the `X-Mme-Client-Info` string and
    /// is replay-guarded (~15 min), so the caller must mint a fresh one per
    /// delegate attempt — never carry one across the 2FA wait.
    async fn generate_validation_data(&self) -> Result<Vec<u8>, PushError> {
        let hw = self.hardware_config()?;

        // 1. Fetch the NAC cert chain (the DRM-root cert's RSA key is what the
        //    session-info-request gets encrypted to).
        let cert_url = get_bag(IDS_BAG, "id-validation-cert")
            .await?
            .into_string()
            .ok_or(PushError::BagKeyNotFound)?;
        let cert_resp = REQWEST.get(cert_url).send().await?;
        let cert_chain: CertsResponse = plist::from_bytes(&cert_resp.bytes().await?)?;
        let certs: Vec<u8> = cert_chain.cert.into();

        // 2. Build the session-info-request (NACInit) for this hardware config.
        let mut out_request = vec![];
        let mut ctx = ValidationCtx::new(&certs, &mut out_request, &hw)?;

        // 3. POST it to Apple's initialize-validation endpoint …
        let init = SessionInfoRequest {
            session_info_request: out_request.into(),
        };
        let info = plist_to_buf(&init)?;
        let init_url = get_bag(IDS_BAG, "id-initialize-validation")
            .await?
            .into_string()
            .ok_or(PushError::BagKeyNotFound)?;
        let activation = REQWEST.post(init_url).body(info).send().await?;

        // 4. … feed the session-info response back in (key establishment) …
        let info_resp: SessionInfoResponse =
            plist::from_bytes(&activation.bytes().await?)?;
        let session_info: Vec<u8> = info_resp.session_info.into();
        ctx.key_establishment(&session_info)?;

        // 5. … then sign into the final validation blob.
        Ok(ctx.sign()?)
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
        // Device UUID — the rustpush macos.rs reference carries `u` in the IDS
        // registration private data; keeps the registration fingerprint tied to
        // the same hardware identity the NAC blob attests.
        d.insert("u".into(), Value::String(self.identity.udid.to_uppercase()));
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

    /// IDS/MME delegate login endpoint. The plist v2 delegate request
    /// (`V2AuthRequest`: delegates + protocol-version + user-info,
    /// `text/x-xml-plist`, plist response) targets this setup.icloud.com
    /// endpoint — upstream rustpush and its forks all use it. The idmsa
    /// `/appleauth/auth/signin` URL is the web-UI JSON flow and would answer
    /// this plist request with JSON/HTML instead of the expected plist.
    fn get_login_url(&self) -> &'static str {
        "https://setup.icloud.com/setup/signin/v2/login"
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

// ---------------------------------------------------------------- NAC helpers

/// Plist shapes for the NAC validation handshake (mirrors rustpush's
/// `macos.rs`): the session-info-request we POST, the session-info response,
/// and the cert-chain response from Apple's validation-cert endpoint.
#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct SessionInfoRequest {
    session_info_request: Data,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct SessionInfoResponse {
    session_info: Data,
}

#[derive(Deserialize)]
struct CertsResponse {
    cert: Data,
}

/// Parse a 12-hex-char MAC (colon- or dash-separated or bare) into 6 raw
/// bytes, as the NAC `io_mac_address` / `rom` fields expect.
fn parse_mac_bytes(mac: &str) -> Result<[u8; 6], PushError> {
    let clean: String = mac
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':' && *c != '-')
        .collect();
    if clean.len() != 12 {
        return Err(PushError::KeyNotFound(format!(
            "MAC must be 12 hex chars, got {clean:?} ({} chars)",
            clean.len()
        )));
    }
    let mut bytes = [0u8; 6];
    for (i, chunk) in clean.as_bytes().chunks(2).enumerate() {
        let s = std::str::from_utf8(chunk)
            .map_err(|e| PushError::KeyNotFound(format!("invalid MAC hex: {e}")))?;
        bytes[i] =
            u8::from_str_radix(s, 16).map_err(|e| PushError::KeyNotFound(format!("invalid MAC hex: {e}")))?;
    }
    Ok(bytes)
}

/// Fabricate a STABLE, plausible root-disk (APFS volume) UUID from the
/// identity. Deterministic (SHA-256 of the serial) so it never changes between
/// sign-ins, and formatted as a UUID v4 like a real disk UUID. `HardwareIdentity`
/// doesn't carry a disk UUID, but the NAC hardware block requires one.
fn fabricate_root_disk_uuid(identity: &HardwareIdentity) -> String {
    let mut hasher = Sha256::new();
    hasher.update(identity.serial.as_bytes());
    hasher.update(b"|cider-root-disk-uuid|");
    let hash = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash[..16]);
    // RFC 4122 version-4 + variant bits (same convention as gen_udid).
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes).to_string().to_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnisette::{AnisetteClient, AnisetteState, DefaultAnisetteProvider};

    /// Non-interactive smoke test for the core sign-in fix: cider's Mac
    /// `login_client_info()` must provision a valid anisette machine-id (ADI)
    /// via the in-process ClearADI provider. Provisioning needs no Apple
    /// credentials, so this runs without a TTY / without signing in. It asserts
    /// (a) the identity we present tells one coherent story — the platform the
    /// provider provisions under (`macOS;15.5` Sequoia era) together with the
    /// fabricated Mac model — and (b) the provisioned headers carry the three
    /// fields Apple's environment/provenance check keys on: the device-id
    /// (`X-Mme-Device-Id`), the machine-id (`X-Apple-I-MD-M`), and the
    /// local-user id (`X-Apple-I-MD-LU`).
    ///
    /// Run with: `cargo test mac_identity_provisions` (needs network).
    #[tokio::test]
    async fn mac_identity_provisions_anisette_machine_id() {
        // Fabricate a stable test identity and the config that presents it.
        let identity = HardwareIdentity::generate(None, Some("cider-anisette-test"));
        let config = MacBotConfig::new(identity, "Cider Test".to_string());
        let login_info = config.login_client_info();

        // (a) Every client-info field must tell one coherent story: the
        //     platform the provider provisions under (built from the same OS
        //     constants as the activation record, so GSA's provenance check —
        //     which cross-references the claim against the ADI — accepts it)
        //     plus the fabricated Mac model.
        let platform = MacBotConfig::platform_claim();
        for field in [
            &login_info.mme_client_info,
            &login_info.mme_client_info_akd,
            &login_info.update_account_bundle_id,
        ] {
            assert!(
                field.contains(&platform),
                "client-info should claim the anisette-declared platform ({platform}), got: {field}"
            );
            assert!(
                field.contains(config.model()),
                "client-info should claim the identity's Mac model ({}), got: {field}",
                config.model()
            );
        }

        // (b) Provision via the in-process ClearADI provider into a throwaway
        //     state dir (never the daemon's real anisette cache), bound to the
        //     identity's device UUID exactly as the daemon does. Apple randomly
        //     refuses some freshly-provisioned machines (`-29003`/`-29004`
        //     "environment mismatch"), so — mirroring the daemon's retry loop —
        //     retry the *same* persisted machine until one sticks, rather than
        //     failing on the first transient refusal.
        let state_dir = std::env::temp_dir().join(format!(
            "cider-anisette-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).expect("create temp anisette state dir");

        let mut anisette = AnisetteClient::new(DefaultAnisetteProvider {
            login_info,
            configuration_path: state_dir.clone(),
            state: Some(AnisetteState::with_device_uuid(&config.get_device_uuid())),
        });
        let mut headers = None;
        let mut last_err = String::new();
        for attempt in 1..=8u32 {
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

        // The provisioned machine must carry a device-id, a machine-id, and
        // the local-user id — GSA's provenance check keys on all three, and
        // the sign-in environment must match the provisioning-time one.
        let device_id = headers
            .get("X-Mme-Device-Id")
            .expect("missing X-Mme-Device-Id header");
        let machine_id = headers
            .get("X-Apple-I-MD-M")
            .expect("missing X-Apple-I-MD-M (machine-id) header");
        let md_lu = headers
            .get("X-Apple-I-MD-LU")
            .expect("missing X-Apple-I-MD-LU (local-user-id) header");
        assert!(!device_id.is_empty(), "device-id should be non-empty");
        assert!(!machine_id.is_empty(), "machine-id should be non-empty");
        assert!(!md_lu.is_empty(), "local-user-id should be non-empty");

        log::info!(
            "anisette provisioning OK: device-id={device_id}, machine-id={}…",
            &machine_id[..machine_id.len().min(12)]
        );
    }
}