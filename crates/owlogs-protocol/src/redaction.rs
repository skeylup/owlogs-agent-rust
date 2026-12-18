//! Which keys and values an agent hides before a row leaves the application.
//!
//! The built-in lists are `contract/redaction.json`, shared by every agent (PHP, Go, Rust)
//! and the server; `tests/redaction.rs` checks this copy against it. A key is split into
//! lowercase segments (on any non-alphanumeric character and on camelCase). Long patterns
//! match the key with its separators removed (`credit_card` matches `creditCardNumber`);
//! short ones match whole segments only (`pin` never matches `shipping`).

/// What a hidden value becomes.
pub const MASK: &str = "********";

/// Matched in the key with its separators removed.
pub const SUBSTRINGS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "secret",
    "token",
    "key",
    "authorization",
    "cookie",
    "credential",
    "signature",
    "twofactor",
    "onetimecode",
    "recoverycode",
    "backupcode",
    "verificationcode",
    "securitycode",
    "creditcard",
    "cardnumber",
    "accountnumber",
    "routingnumber",
    "sortcode",
    "bankaccount",
    "socialsecurity",
    "sessionid",
    "sessid",
    "connectionstring",
];

/// Matched as whole segments, or a run of consecutive ones (`exp_month`).
pub const SEGMENTS: &[&str] = &[
    "otp",
    "totp",
    "hotp",
    "mfa",
    "2fa",
    "pin",
    "pwd",
    "pw",
    "auth",
    "jwt",
    "bearer",
    "csrf",
    "xsrf",
    "dsn",
    "salt",
    "card",
    "pan",
    "cvc",
    "cvv",
    "cvv2",
    "cvn",
    "csc",
    "last4",
    "last_four",
    "exp_month",
    "exp_year",
    "expiry",
    "expiry_month",
    "expiry_year",
    "expiration_month",
    "expiration_year",
    "pm_type",
    "stripe_id",
    "payment_method",
    "billing_details",
    "billing_address",
    "shipping_details",
    "customer_email",
    "customer_phone",
    "customer_address",
    "customer_name",
    "customer_details",
    "customer_tax_ids",
    "receipt_email",
    "iban",
    "bban",
    "bic",
    "swift",
    "rib",
    "ssn",
    "nir",
    "nif",
    "nino",
    "passport",
    "tax_id",
    "national_id",
    "id_card",
    "id_number",
];

/// Decides whether a key holds a secret or payment, identity or one-time-code data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyMatcher {
    /// Compact (no separators), lowercase.
    substrings: Vec<String>,
    /// `_seg1_seg2_`, lowercase.
    segments: Vec<String>,
}

impl KeyMatcher {
    /// The built-in lists only.
    pub fn builtin() -> Self {
        Self::new(true, &[])
    }

    /// The built-in lists (unless `builtin` is false) plus the application's own patterns,
    /// matched like the built-in substrings.
    pub fn new(builtin: bool, extra: &[String]) -> Self {
        let mut substrings: Vec<String> = Vec::new();
        let mut segments: Vec<String> = Vec::new();
        if builtin {
            substrings.extend(SUBSTRINGS.iter().map(|pattern| compact(pattern)));
            segments.extend(SEGMENTS.iter().map(|pattern| wrapped(&split(pattern))));
        }
        substrings.extend(
            extra
                .iter()
                .map(|pattern| compact(pattern))
                .filter(|pattern| !pattern.is_empty()),
        );
        substrings.sort();
        substrings.dedup();

        Self {
            substrings,
            segments,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.substrings.is_empty() && self.segments.is_empty()
    }

    /// True when the value under `key` must be hidden.
    pub fn is_sensitive(&self, key: &str) -> bool {
        if self.is_empty() || key.is_empty() {
            return false;
        }
        if is_plain(key) {
            return self.matches_plain(key);
        }
        let parts = split(key);
        self.matches(&parts.concat(), &wrapped(&parts))
    }

    /// A `snake_case` key, the common shape: its segments are its words, nothing to split.
    fn matches_plain(&self, key: &str) -> bool {
        if !key.contains('_') {
            // One segment: a segment pattern matches it only when it is that very word.
            return self
                .substrings
                .iter()
                .any(|pattern| key.contains(pattern.as_str()))
                || self.segments.iter().any(|pattern| {
                    pattern.len() == key.len() + 2 && &pattern[1..pattern.len() - 1] == key
                });
        }
        let compact: String = key.chars().filter(|&c| c != '_').collect();
        self.matches(&compact, &format!("_{key}_"))
    }

    fn matches(&self, compact: &str, wrapped: &str) -> bool {
        self.substrings
            .iter()
            .any(|pattern| compact.contains(pattern.as_str()))
            || self
                .segments
                .iter()
                .any(|pattern| wrapped.contains(pattern.as_str()))
    }
}

/// Lowercase ASCII words joined by single underscores: `split` would give back its words.
fn is_plain(key: &str) -> bool {
    let bytes = key.as_bytes();
    bytes.first() != Some(&b'_')
        && bytes.last() != Some(&b'_')
        && !key.contains("__")
        && bytes
            .iter()
            .all(|&byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// Lowercase segments of a key: split on non-alphanumeric characters and on camelCase
/// (`APIKey` -> api, key; `cvv2` and `last4` stay whole).
pub fn split(key: &str) -> Vec<String> {
    let chars: Vec<char> = key.chars().collect();
    let mut parts = Vec::new();
    let mut current = String::new();
    for (index, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
            }
            continue;
        }
        if c.is_uppercase() && !current.is_empty() {
            let previous = chars[index - 1];
            let next_is_lower = chars.get(index + 1).is_some_and(|next| next.is_lowercase());
            if previous.is_lowercase()
                || previous.is_ascii_digit()
                || (previous.is_uppercase() && next_is_lower)
            {
                parts.push(std::mem::take(&mut current));
            }
        }
        current.extend(c.to_lowercase());
    }
    if !current.is_empty() {
        parts.push(current);
    }

    parts
}

fn compact(pattern: &str) -> String {
    split(pattern).concat()
}

fn wrapped(parts: &[String]) -> String {
    format!("_{}_", parts.join("_"))
}

/// The value detectors (`values` of the contract): card numbers (Luhn), IBANs (mod 97) and
/// JWTs are replaced by [`MASK`]. `None` when the text holds none of them.
pub fn scrub(text: &str) -> Option<String> {
    let mut spans = Vec::new();
    find_cards(text, &mut spans);
    find_ibans(text, &mut spans);
    find_jwts(text, &mut spans);
    if spans.is_empty() {
        return None;
    }
    spans.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (start, end) in spans {
        if start < at {
            continue;
        }
        out.push_str(&text[at..start]);
        out.push_str(MASK);
        at = end;
    }
    out.push_str(&text[at..]);

    Some(out)
}

const MIN_CARD_DIGITS: usize = 13;
const MAX_CARD_DIGITS: usize = 19;

/// Runs of 13 to 19 digits, single spaces or dashes allowed between them, starting with 2 to 6
/// (the card networks; database ids and timestamps mostly start with 1) and Luhn-valid.
fn find_cards(text: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() || (index > 0 && bytes[index - 1].is_ascii_alphanumeric())
        {
            index += 1;
            continue;
        }
        let start = index;
        let mut end = index;
        let mut digits = String::new();
        let mut cursor = index;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if byte.is_ascii_digit() {
                digits.push(byte as char);
                cursor += 1;
                end = cursor;
            } else if (byte == b' ' || byte == b'-')
                && bytes.get(cursor + 1).is_some_and(u8::is_ascii_digit)
            {
                cursor += 1;
            } else {
                break;
            }
        }
        let bounded = bytes
            .get(end)
            .is_none_or(|next| !next.is_ascii_alphanumeric());
        if bounded
            && (MIN_CARD_DIGITS..=MAX_CARD_DIGITS).contains(&digits.len())
            && matches!(digits.as_bytes()[0], b'2'..=b'6')
            && luhn(&digits)
        {
            spans.push((start, end));
        }
        index = end.max(start + 1);
    }
}

fn luhn(digits: &str) -> bool {
    let sum: u32 = digits
        .bytes()
        .rev()
        .enumerate()
        .map(|(position, byte)| {
            let digit = u32::from(byte - b'0');
            if !position.is_multiple_of(2) {
                let doubled = digit * 2;
                if doubled > 9 { doubled - 9 } else { doubled }
            } else {
                digit
            }
        })
        .sum();

    sum.is_multiple_of(10)
}

const MIN_IBAN_LEN: usize = 15;
const MAX_IBAN_LEN: usize = 34;

/// Two capital letters, two digits, then capitals and digits (single spaces allowed between
/// groups), 15 to 34 characters in all, valid under ISO 7064 mod 97.
fn find_ibans(text: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index + 4 <= bytes.len() {
        let starts = bytes[index].is_ascii_uppercase()
            && bytes[index + 1].is_ascii_uppercase()
            && bytes[index + 2].is_ascii_digit()
            && bytes[index + 3].is_ascii_digit()
            && (index == 0 || !bytes[index - 1].is_ascii_alphanumeric());
        if !starts {
            index += 1;
            continue;
        }
        let mut compacted = String::new();
        let mut cursor = index;
        let mut end = index;
        while cursor < bytes.len() && compacted.len() < MAX_IBAN_LEN {
            let byte = bytes[cursor];
            if byte.is_ascii_uppercase() || byte.is_ascii_digit() {
                compacted.push(byte as char);
                cursor += 1;
                end = cursor;
            } else if byte == b' '
                && bytes
                    .get(cursor + 1)
                    .is_some_and(|next| next.is_ascii_uppercase() || next.is_ascii_digit())
            {
                cursor += 1;
            } else {
                break;
            }
        }
        // The longest valid prefix, so that a word typed after the IBAN is not swallowed.
        let found = (MIN_IBAN_LEN..=compacted.len()).rev().find(|&len| {
            let boundary = position_after(bytes, index, len);
            bytes
                .get(boundary)
                .is_none_or(|next| !next.is_ascii_alphanumeric())
                && iban_valid(&compacted[..len])
        });
        match found {
            Some(len) => {
                let stop = position_after(bytes, index, len);
                spans.push((index, stop));
                index = stop;
            }
            None => index = end.max(index + 1),
        }
    }
}

/// The byte just after the first `count` letters and digits from `start` (spaces skipped).
fn position_after(bytes: &[u8], start: usize, count: usize) -> usize {
    let mut seen = 0;
    let mut cursor = start;
    while cursor < bytes.len() && seen < count {
        if bytes[cursor] != b' ' {
            seen += 1;
        }
        cursor += 1;
    }

    cursor
}

fn iban_valid(iban: &str) -> bool {
    let rotated = iban[4..].bytes().chain(iban[..4].bytes());
    let mut remainder: u32 = 0;
    for byte in rotated {
        let value = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'A'..=b'Z' => u32::from(byte - b'A') + 10,
            _ => return false,
        };
        remainder = if value >= 10 {
            (remainder * 100 + value) % 97
        } else {
            (remainder * 10 + value) % 97
        };
    }

    remainder == 1
}

const MIN_JWT_PART: usize = 10;

/// `eyJ…` header, payload and signature in base64url, each part at least 10 characters.
fn find_jwts(text: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = text.as_bytes();
    let base64url = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_';
    let mut from = 0;
    while let Some(offset) = text[from..].find("eyJ") {
        let start = from + offset;
        from = start + 3;
        if start > 0 && base64url(bytes[start - 1]) {
            continue;
        }
        let mut cursor = start;
        let mut parts = 0;
        loop {
            let part_start = cursor;
            while cursor < bytes.len() && base64url(bytes[cursor]) {
                cursor += 1;
            }
            if cursor - part_start < MIN_JWT_PART {
                break;
            }
            parts += 1;
            if parts == 3 || bytes.get(cursor) != Some(&b'.') {
                break;
            }
            cursor += 1;
        }
        if parts == 3 {
            spans.push((start, cursor));
            from = cursor;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_split_on_separators_and_camel_case() {
        assert_eq!(split("X-Api-Key"), ["x", "api", "key"]);
        assert_eq!(split("APIKey"), ["api", "key"]);
        assert_eq!(split("pmLastFour"), ["pm", "last", "four"]);
        assert_eq!(split("cvv2"), ["cvv2"]);
        assert_eq!(split("2fa_code"), ["2fa", "code"]);
        assert_eq!(split("__card..number"), ["card", "number"]);
    }

    #[test]
    fn extra_patterns_add_to_the_builtin_ones_or_replace_them() {
        let extra = vec!["internal_note".to_owned()];
        let with = KeyMatcher::new(true, &extra);
        assert!(with.is_sensitive("internalNote"));
        assert!(with.is_sensitive("password"));

        let only = KeyMatcher::new(false, &extra);
        assert!(only.is_sensitive("internal_note"));
        assert!(!only.is_sensitive("password"));
        assert!(KeyMatcher::new(false, &[]).is_empty());
    }

    #[test]
    fn plain_keys_are_judged_like_split_ones() {
        let matcher = KeyMatcher::builtin();
        for key in [
            "pin",
            "shipping",
            "card_exp_month",
            "exp",
            "user_pin_code",
            "pm_last_four",
            "description",
            "last4",
        ] {
            let parts = split(key);
            assert!(is_plain(key), "{key}");
            assert_eq!(
                matcher.is_sensitive(key),
                matcher.matches(&parts.concat(), &wrapped(&parts)),
                "{key}"
            );
        }
        assert!(!is_plain("_pin") && !is_plain("a__b") && !is_plain("Pin") && !is_plain("a-b"));
    }

    #[test]
    fn overlapping_detections_are_masked_once() {
        assert_eq!(scrub("4242424242424242").as_deref(), Some(MASK));
        assert_eq!(scrub("x"), None);
    }
}
