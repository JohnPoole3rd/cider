//! The fabricated Apple hardware identity: the type the rest of the program
//! consumes, plus `generate()` — the logic behind the `init` command.
//!
//! Every identifier follows a *public* format convention, so you never need a Mac
//! or any hardware extraction:
//!
//!   - Serial / MLB structure ... OpenCore `macserial/FORMAT.md`
//!   - UDID (Mac = random UUID) . theapplewiki.com/wiki/UDID
//!   - MAC OUI prefixes ......... IEEE OUI registry ("Apple, Inc.")
//!   - Model + Board IDs ........ public Mac model lists (mrmacintosh.com)
//!
//! Apple validates *plausibility*, not authenticity, so a self-consistent
//! fabricated set is all that's required. Three rules:
//!   1. Plausible format — each field matches its public convention.
//!   2. Self-consistent  — serial/MLB year-week agree with the model's era.
//!   3. Stable           — pass a `seed` for a reproducible set, or just save the
//!                         JSON and reuse it. Never regenerate between sign-ins.

use std::path::Path;

use anyhow::{Context, Result};
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};

// ------------------------------------------------------------------ public data

/// Intel Mac models: (product_type, board_id, era_year, description).
/// Board IDs from public Mac model lists (mrmacintosh.com). Extend to add more.
pub const INTEL_MODELS: &[(&str, &str, u32, &str)] = &[
    ("MacBookPro13,3", "Mac-5C1335B4D5561EAA", 2016, "MacBook Pro 13-inch (2016)"),
    ("MacBookPro14,3", "Mac-551B86E5744E2388", 2017, "MacBook Pro 15-inch (Mid 2017)"),
    ("MacBookPro15,1", "Mac-937A206F2EE63C01", 2018, "MacBook Pro 15-inch (Mid 2018)"),
    ("MacBookPro15,2", "Mac-827FB448E656EC26", 2018, "MacBook Pro 13-inch (Mid 2018)"),
    ("MacBookPro15,3", "Mac-1E7E29AD0135F9BC", 2019, "MacBook Pro 15-inch (Mid 2019)"),
    ("MacBookPro15,4", "Mac-53FDB3D8DB8CA971", 2019, "MacBook Pro 13-inch (Mid 2019)"),
    ("MacBookPro16,1", "Mac-E1008331FDC96864", 2019, "MacBook Pro 16-inch (Late 2019)"),
    ("MacBookPro16,2", "Mac-5F9802EFE386AA28", 2020, "MacBook Pro 13-inch (2020)"),
    ("MacBookPro16,3", "Mac-E7203C0F68AA0004", 2020, "MacBook Pro 13-inch (2020)"),
    ("MacBookPro16,4", "Mac-A61BADE1FDAD7B05", 2020, "MacBook Pro 16-inch (2020)"),
];

/// Serial year -> the two allowed year characters (OpenCore FORMAT.md).
fn serial_year_chars(year: u32) -> &'static str {
    match year {
        2010 | 2020 => "CD",
        2011 | 2021 => "FG",
        2012 => "HJ",
        2013 => "KL",
        2014 => "MN",
        2015 => "PQ",
        2016 => "RS",
        2017 => "TV",
        2018 => "WX",
        _ => "YZ", // 2019 and anything newer
    }
}

/// Serial week characters (subset of the OpenCore FORMAT.md table).
const SERIAL_WEEK: &[u8] = b"123456789CDFGHJKLMNPQRTVWX";
/// Illustrative 3-char manufacturing-location codes (plausible, not standardized).
const LOCATIONS: &[&str] = &["F5K", "G6L", "C02", "HVK", "J41", "R93", "V4H", "W86"];
/// Apple OUI prefixes (IEEE registry, "Apple, Inc."); the suffix is randomized.
const APPLE_OUIS: &[&str] = &["F01898", "A4D1D2", "A4CF99", "A4D18C", "A4D23E", "F004E1", "F01FC7"];
/// Base-34-ish alphabet (no I/O to avoid ambiguity).
const BASE34: &[u8] = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ";
/// Uppercase hex for the MAC suffix.
const HEX: &[u8] = b"0123456789ABCDEF";

// ------------------------------------------------------------------ the type

/// The fabricated Apple hardware identity. Produced by `init` (see `generate`).
/// Keep it **stable** — reuse the same set across sign-ins; never regenerate
/// between them, or Apple sees a "new device" every time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareIdentity {
    /// e.g. "MacBookPro16,1" — activation `product_type` / `product_version`.
    pub product_type: String,
    /// Human-readable model, e.g. "MacBook Pro 16-inch (Late 2019)".
    pub model_description: String,
    /// Logic-board id, e.g. "Mac-E1008331FDC96864" (activation plausibility).
    pub board_id: String,
    /// Era year (e.g. 2019) — keeps serial/MLB year-week self-consistent.
    pub era_year: u32,
    /// Device serial — `get_serial_number`, activation `serial_number`.
    pub serial: String,
    /// Main logic board serial — IDS registration plausibility.
    pub mlb: String,
    /// UDID — `get_device_uuid` / `get_udid`, activation `UniqueDeviceID`.
    pub udid: String,
    /// MAC address (colon form) — network identity / ROM field.
    pub mac: String,
    /// MAC without separators — the "ROM" field Apple uses for network identity.
    pub mac_rom: String,
}

impl HardwareIdentity {
    /// Load + parse the identity JSON. Fails loudly if missing or malformed, since
    /// a wrong identity breaks activation in subtle ways. (`cmd_run` fabricates
    /// and persists one automatically when the file is missing.)
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| {
            format!(
                "reading hardware identity at {} (missing or unreadable — `cider run` fabricates one if absent)",
                path.display()
            )
        })?;
        let id: HardwareIdentity = serde_json::from_str(&raw)
            .with_context(|| format!("parsing hardware identity at {}", path.display()))?;
        Ok(id)
    }

    /// Lowercased UDID, as Apple's `X-Client-UDID` header expects it.
    pub fn udid_lower(&self) -> String {
        self.udid.to_lowercase()
    }

    /// Write the identity as pretty JSON (what `init` persists).
    pub fn to_json_file(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, format!("{json}\n"))
            .with_context(|| format!("writing hardware identity to {}", path.display()))?;
        Ok(())
    }

    // ---------------------------------------------------------------- generate

    /// Fabricate a new, self-consistent identity.
    ///
    /// * `model` — a product_type like "MacBookPro16,1"; `None` picks one at random.
    ///   An unknown model falls back to a generic board id + mid era.
    /// * `seed`  — pins the set (reproducible); `None` uses OS entropy.
    pub fn generate(model: Option<&str>, seed: Option<&str>) -> Self {
        let mut rng = match seed {
            Some(s) => rand::rngs::StdRng::seed_from_u64(seed_to_u64(s)),
            None => rand::rngs::StdRng::from_entropy(),
        };

        // Resolve the model -> (product_type, board_id, era_year, description).
        let (product_type, board_id, era_year, description): (&str, &str, u32, &str) =
            match model {
                Some(m) => INTEL_MODELS
                    .iter()
                    .find(|(name, _, _, _)| *name == m)
                    .map(|(n, b, y, d)| (*n, *b, *y, *d))
                    // Graceful fallback for unknown models: generic board + mid era.
                    .unwrap_or((m, "Mac-0000000000000000", 2019, m)),
                None => INTEL_MODELS[rng.gen_range(0..INTEL_MODELS.len())],
            };

        let location = pick(&mut rng, LOCATIONS);
        let mac = format!("{}{}", pick(&mut rng, APPLE_OUIS), chars(&mut rng, 6, HEX));

        HardwareIdentity {
            product_type: product_type.to_string(),
            model_description: description.to_string(),
            board_id: board_id.to_string(),
            era_year,
            serial: gen_serial(&mut rng, era_year, location),
            mlb: gen_mlb(&mut rng, era_year, location),
            udid: gen_udid(&mut rng),
            mac: colon_mac(&mac),
            mac_rom: mac,
        }
    }
}

// ------------------------------------------------------------------ generators

/// New 12-char serial: LLL + Y + W + SSS + PPPP.
fn gen_serial(rng: &mut impl Rng, year: u32, location: &str) -> String {
    let year_chars = serial_year_chars(year).as_bytes();
    format!(
        "{location}{}{}{}{}",
        pick(rng, year_chars) as char,
        pick(rng, SERIAL_WEEK) as char,
        chars(rng, 3, BASE34),
        chars(rng, 4, BASE34),
    )
}

/// New 17-char MLB: LLL + Y + WW + III + AA + EEEE + CC. The logic board is
/// manufactured slightly before the product, so the year digit is (year - 1) % 10.
fn gen_mlb(rng: &mut impl Rng, year: u32, location: &str) -> String {
    format!(
        "{location}{}{}{}{}{}{}",
        (year - 1) % 10,
        digits(rng, 2), // week
        digits(rng, 3), // item (numeric)
        chars(rng, 2, BASE34), // infix
        chars(rng, 4, BASE34), // product board (EEE)
        chars(rng, 2, BASE34), // suffix
    )
}

/// A random UUID (version 4, uppercased), drawn from `rng` so a seed reproduces it.
fn gen_udid(rng: &mut impl rand::RngCore) -> String {
    let mut bytes = [0u8; 16];
    rng.fill_bytes(&mut bytes);
    // Set RFC 4122 version-4 + variant bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string().to_uppercase()
}

// ------------------------------------------------------------------ tiny helpers

/// Pick a random element (clone) from a slice.
fn pick<T: Clone, R: Rng + ?Sized>(rng: &mut R, slice: &[T]) -> T {
    slice[rng.gen_range(0..slice.len())].clone()
}

/// `n` random characters from `alphabet` (as a String).
fn chars<R: Rng + ?Sized>(rng: &mut R, n: usize, alphabet: &[u8]) -> String {
    (0..n)
        .map(|_| alphabet[rng.gen_range(0..alphabet.len())] as char)
        .collect()
}

/// `n` random decimal digits (as a String).
fn digits<R: Rng + ?Sized>(rng: &mut R, n: usize) -> String {
    (0..n).map(|_| (b'0' + rng.gen_range(0..10) as u8) as char).collect()
}

/// "A4D18C4EEE5E" -> "A4:D1:8C:4E:EE:5E".
fn colon_mac(mac12: &str) -> String {
    mac12
        .as_bytes()
        .chunks(2)
        .map(|c| String::from_utf8_lossy(c))
        .collect::<Vec<_>>()
        .join(":")
}

/// Deterministic u64 from a seed string (FNV-1a — stable across Rust versions,
/// unlike the std hasher, so a seed always reproduces the same set).
fn seed_to_u64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}