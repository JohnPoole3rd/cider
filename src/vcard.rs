//! The bot's own vCard (contact card): generated from the `vcard:` config
//! section plus the bot's signed-in address, so anyone in the chat can save
//! the bot with one tap. vCard 3.0 — the format every Apple client (and most
//! non-Apple ones) imports without complaint.

/// Build the bot's vCard 3.0.
///
/// - `name`: display name (FN); vCard value escaping applied.
/// - `address`: the bot's iMessage address — an email becomes `EMAIL`,
///   anything else (a phone number) becomes `TEL`; both typed `HOME` (the
///   standard default label) so Apple clients auto-detect and file them
///   normally. The value is the bare address: a `mailto:` / `tel:` URI
///   prefix on the input is stripped, the card carries the address itself,
///   not a link.
/// - `photo`: optional image bytes — the PHOTO line's TYPE is inferred from
///   the magic bytes (JPEG/PNG/GIF); an unrecognised format gets no PHOTO
///   line rather than a wrong one.
///
/// Lines are CRLF-terminated per the vCard spec.
pub fn build_vcard(name: &str, address: &str, photo: Option<&[u8]>) -> String {
    let mut s = String::new();
    s.push_str("BEGIN:VCARD\r\n");
    s.push_str("VERSION:3.0\r\n");
    s.push_str(&format!("FN:{}\r\n", escape_value(name)));
    let address = bare_address(address);
    if address.contains('@') {
        s.push_str(&format!("EMAIL;TYPE=HOME:{address}\r\n"));
    } else if !address.is_empty() {
        s.push_str(&format!("TEL;TYPE=HOME:{address}\r\n"));
    }
    if let Some(bytes) = photo {
        if let Some(t) = photo_type(bytes) {
            use base64::Engine;
            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            s.push_str(&format!("PHOTO;ENCODING=b;TYPE={t}:{b64}\r\n"));
        }
    }
    s.push_str("END:VCARD\r\n");
    s
}

/// The bare address for the card's EMAIL/TEL line: trimmed, with any
/// `mailto:` / `tel:` URI prefix stripped (case-insensitive) — the card
/// carries the address itself, not a link.
fn bare_address(address: &str) -> String {
    let trimmed = address.trim();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["mailto:", "tel:"] {
        if lower.starts_with(prefix) {
            return trimmed[prefix.len()..].trim().to_string();
        }
    }
    trimmed.to_string()
}

/// vCard 3.0 value escaping: backslash, semicolon, comma, and newlines.
fn escape_value(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' | ',' => out.push_str(&format!("\\{ch}")),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            _ => out.push(ch),
        }
    }
    out
}

/// PHOTO TYPE from the magic bytes: JPEG, PNG, or GIF; `None` = unrecognised
/// (the caller omits the PHOTO line rather than guess).
pub fn photo_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("JPEG")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("PNG")
    } else if bytes.starts_with(b"GIF8") {
        Some("GIF")
    } else {
        None
    }
}

/// A safe `.vcf` file name for a display name ("Cider Bot" →
/// "Cider Bot.vcf"); anything non-alphanumeric becomes an underscore, and an
/// all-symbol name falls back to "contact".
pub fn vcard_file_name(name: &str) -> String {
    let stem: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = stem.trim();
    // An all-symbol name ("***") sanitises to nothing but underscores —
    // fall back to a generic stem.
    let stem = if stem.trim_matches('_').trim().is_empty() {
        "contact"
    } else {
        stem
    };
    format!("{stem}.vcf")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The basic card: version, escaped display name, and the HOME-typed
    /// address line — CRLF-terminated per spec.
    #[test]
    fn build_vcard_basic_card() {
        let v = build_vcard("Cider, the Bot", "bot@example.com", None);
        assert!(v.starts_with("BEGIN:VCARD\r\nVERSION:3.0\r\n"), "{v}");
        assert!(v.ends_with("END:VCARD\r\n"), "{v}");
        // Comma escaped; email carries the bare address under the default
        // HOME label (Apple files and auto-detects it normally).
        assert!(v.contains("FN:Cider\\, the Bot\r\n"), "{v}");
        assert!(v.contains("EMAIL;TYPE=HOME:bot@example.com\r\n"), "{v}");
        // No photo configured → no PHOTO line.
        assert!(!v.contains("PHOTO"), "{v}");
    }

    /// A phone-shaped address becomes TEL, not EMAIL.
    #[test]
    fn build_vcard_phone_address_uses_tel() {
        let v = build_vcard("Bot", "+14155551234", None);
        assert!(v.contains("TEL;TYPE=HOME:+14155551234\r\n"), "{v}");
        assert!(!v.contains("EMAIL"), "{v}");
    }

    /// A `mailto:` / `tel:` URI prefix on the input is stripped — the card
    /// carries the bare address, not a link.
    #[test]
    fn build_vcard_strips_uri_prefixes() {
        let v = build_vcard("Bot", "mailto:bot@example.com", None);
        assert!(v.contains("EMAIL;TYPE=HOME:bot@example.com\r\n"), "{v}");
        assert!(!v.contains("mailto"), "{v}");

        // Uppercase prefix strips the same (case-insensitive).
        let v = build_vcard("Bot", "TEL:+14155551234", None);
        assert!(v.contains("TEL;TYPE=HOME:+14155551234\r\n"), "{v}");
    }

    /// The photo line carries base64 bytes with a TYPE inferred from the
    /// magic bytes; an unrecognised image format omits PHOTO entirely.
    #[test]
    fn build_vcard_photo_line() {
        let jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
        let v = build_vcard("Bot", "b@x.com", Some(&jpeg));
        assert!(v.contains("PHOTO;ENCODING=b;TYPE=JPEG:"), "{v}");
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
        assert!(v.contains(&b64), "{v}");

        let png: Vec<u8> = b"\x89PNG\r\n\x1a\nrest".to_vec();
        assert!(build_vcard("Bot", "b@x.com", Some(&png)).contains("TYPE=PNG:"));

        let weird: Vec<u8> = b"RIFFxxxx".to_vec(); // e.g. WebP — no TYPE guess
        let v = build_vcard("Bot", "b@x.com", Some(&weird));
        assert!(!v.contains("PHOTO"), "{v}");
    }

    /// File names sanitise to a safe `.vcf` stem.
    #[test]
    fn vcard_file_names() {
        assert_eq!(vcard_file_name("Cider Bot"), "Cider Bot.vcf");
        assert_eq!(vcard_file_name("bot#1!"), "bot_1_.vcf");
        assert_eq!(vcard_file_name("***"), "contact.vcf");
    }
}