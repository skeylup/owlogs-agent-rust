//! How a value is hidden: the text helpers of the `partial`, `hash` and `mask` actions and the
//! rewriting of URL query parameters.

use std::borrow::Cow;
use std::net::IpAddr;

use serde_json::Value;

use crate::redaction::MASK;

/// Hex characters kept from the HMAC: 128 bits, and `h:` + 32 fits `ip` (45) and `user_id` (64).
const HASH_HEX_LEN: usize = 32;
const HASH_PREFIX: &str = "h:";
/// Characters kept at each end of a text by `partial`.
const PARTIAL_KEPT: usize = 2;
/// Longest email address (RFC 5321).
const EMAIL_MAX_LEN: usize = 254;

/// Already hashed or masked.
pub fn is_hidden_text(text: &str) -> bool {
    text == MASK || is_hashed_text(text)
}

pub fn is_hashed_text(text: &str) -> bool {
    text.len() == HASH_PREFIX.len() + HASH_HEX_LEN
        && text.starts_with(HASH_PREFIX)
        && text[HASH_PREFIX.len()..]
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
}

/// `h:` and the first 32 hex characters of HMAC-SHA256(key, value as text). Objects are read
/// with their keys sorted, so the same object hashes the same whatever order it was sent in.
#[cfg(feature = "keyed-hash")]
pub fn keyed_hash(key: &[u8], value: &Value) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    let text = match value {
        Value::Object(_) | Value::Array(_) => {
            let mut sorted = value.clone();
            sorted.sort_all_objects();
            sorted.to_string()
        }
        other => text_of(other),
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key) else {
        return MASK.to_owned();
    };
    mac.update(text.as_bytes());
    let digest = hex::encode(mac.finalize().into_bytes());

    format!("{HASH_PREFIX}{}", &digest[..HASH_HEX_LEN])
}

pub(super) fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// One `@`, something on each side, a dot in the domain, no space: an email address, not a
/// sentence that holds an `@`.
pub fn is_email(text: &str) -> bool {
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    text.len() <= EMAIL_MAX_LEN
        && !local.is_empty()
        && !domain.contains('@')
        && !text.contains(char::is_whitespace)
        && domain
            .split_once('.')
            .is_some_and(|(host, tld)| !host.is_empty() && !tld.is_empty())
}

/// `***@example.com` for an email, the network of an IP, the ends of any other text.
pub fn partial(value: &Value) -> String {
    let Value::String(text) = value else {
        return MASK.to_owned();
    };
    if is_email(text)
        && let Some((_, domain)) = text.rsplit_once('@')
    {
        return format!("***@{domain}");
    }
    if text.parse::<IpAddr>().is_ok() {
        return truncate_ip(text);
    }

    ends(text)
}

/// The first and last characters of a text (`ad***ce`); a short text is hidden whole.
pub fn ends(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= PARTIAL_KEPT * 3 {
        return MASK.to_owned();
    }
    let head: String = chars[..PARTIAL_KEPT].iter().collect();
    let tail: String = chars[chars.len() - PARTIAL_KEPT..].iter().collect();

    format!("{head}***{tail}")
}

/// IPv4 without its last byte (`203.0.113.0`), IPv6 kept to its /48 (`2001:db8:85a3::`).
pub fn truncate_ip(ip: &str) -> String {
    match ip.trim().parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            let [a, b, c, _] = v4.octets();
            format!("{a}.{b}.{c}.0")
        }
        Ok(IpAddr::V6(v6)) => {
            let [a, b, c, ..] = v6.segments();
            format!("{a:x}:{b:x}:{c:x}::")
        }
        Err(_) => MASK.to_owned(),
    }
}

/// What `change` makes of a `name=value` parameter: `None` keeps it, `Some(None)` drops it,
/// `Some(Some(value))` replaces its value (already encoded).
type ParamChange<'a> = dyn Fn(&str, &str) -> Option<Option<String>> + 'a;

/// Rewrites the parameters of `uri` (its query, and a fragment written as one, as OAuth does)
/// that `change` names; `None` when nothing changed.
pub fn rewrite_query(
    uri: &str,
    change: impl Fn(&str, &str) -> Option<Option<String>>,
) -> Option<String> {
    let (head, fragment) = match uri.split_once('#') {
        Some((head, fragment)) => (head, Some(fragment)),
        None => (uri, None),
    };
    let (path, query) = match head.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (head, None),
    };
    let new_query = query.and_then(|query| rewrite_pairs(query, &change));
    let new_fragment = fragment
        .filter(|fragment| fragment.contains('='))
        .and_then(|fragment| rewrite_pairs(fragment, &change));
    if new_query.is_none() && new_fragment.is_none() {
        return None;
    }
    let mut out = path.to_owned();
    if let Some(query) = new_query.or_else(|| query.map(str::to_owned))
        && !query.is_empty()
    {
        out.push('?');
        out.push_str(&query);
    }
    if let Some(fragment) = new_fragment.or_else(|| fragment.map(str::to_owned))
        && !fragment.is_empty()
    {
        out.push('#');
        out.push_str(&fragment);
    }

    Some(out)
}

/// `a=1&b=2` with the parameters `change` names rewritten; `None` when none is.
fn rewrite_pairs(pairs: &str, change: &ParamChange<'_>) -> Option<String> {
    let mut changed = false;
    let mut kept: Vec<Cow<'_, str>> = Vec::new();
    for part in pairs.split('&') {
        let (name, value) = part.split_once('=').unwrap_or((part, ""));
        match change(&decoded(name), value) {
            None => kept.push(Cow::Borrowed(part)),
            Some(None) => changed = true,
            Some(Some(new)) => {
                changed = true;
                kept.push(Cow::Owned(format!("{name}={new}")));
            }
        }
    }

    changed.then(|| kept.join("&"))
}

/// A parameter as the application reads it (`pass%77ord` is `password`, `+` a space).
pub fn decoded(text: &str) -> Cow<'_, str> {
    if !text.contains(['%', '+']) {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|byte| (*byte as char).to_digit(16));
        match (bytes[index], hex(index + 1), hex(index + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
            (b'+', _, _) => out.push(b' '),
            (byte, _, _) => out.push(byte),
        }
        index += 1;
    }
    match String::from_utf8(out) {
        Ok(text) => Cow::Owned(text),
        Err(_) => Cow::Borrowed(text),
    }
}

/// A value written back into a query: what is not plain is percent-encoded. `*`, `:` and `@`
/// stay readable (`********`, `h:…`, `***@example.com`).
pub fn encoded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~*:@".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
