//! Hides secrets, payment, identity and one-time-code data before a row leaves the
//! application, with the lists every Owlogs agent shares
//! (`owlogs-protocol/contract/redaction.json`).

use owlogs_protocol::LogRecord;
use owlogs_protocol::redaction::{KeyMatcher, MASK, scrub};
use serde_json::Value;

/// What a [`crate::Reporter`] hides: the keys of [`KeyMatcher`], and card numbers, IBANs and
/// JWTs found in any other text value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redaction {
    keys: KeyMatcher,
    values: bool,
}

impl Default for Redaction {
    fn default() -> Self {
        Self::new(true, &[], true)
    }
}

impl Redaction {
    /// `builtin`: the shared list; `extra`: the application's own key patterns, added to it;
    /// `values`: the card, IBAN and JWT detectors.
    pub fn new(builtin: bool, extra: &[String], values: bool) -> Self {
        Self {
            keys: KeyMatcher::new(builtin, extra),
            values,
        }
    }

    fn is_off(&self) -> bool {
        self.keys.is_empty() && !self.values
    }
}

pub(crate) fn redact(record: &mut LogRecord, redaction: &Redaction) {
    if redaction.is_off() {
        return;
    }
    for value in [
        &mut record.context,
        &mut record.extra,
        &mut record.request_input,
        &mut record.job_props,
        &mut record.measures,
    ]
    .into_iter()
    .flatten()
    {
        hide(value, redaction);
    }
    if let Some(uri) = &mut record.uri {
        *uri = hide_query(uri, redaction);
    }
}

fn hide(value: &mut Value, redaction: &Redaction) {
    match value {
        Value::Object(map) => {
            for (name, item) in map.iter_mut() {
                if redaction.keys.is_sensitive(name) {
                    *item = Value::from(MASK);
                } else {
                    hide(item, redaction);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| hide(item, redaction)),
        Value::String(text) if redaction.values => {
            if let Some(scrubbed) = scrub(text) {
                *text = scrubbed;
            }
        }
        _ => {}
    }
}

fn hide_query(uri: &str, redaction: &Redaction) -> String {
    let Some((path, query)) = uri.split_once('?') else {
        return uri.to_owned();
    };
    let query: Vec<String> = query
        .split('&')
        .map(|part| match part.split_once('=') {
            Some((name, _)) if redaction.keys.is_sensitive(&percent_decoded(name)) => {
                format!("{name}={MASK}")
            }
            _ => part.to_owned(),
        })
        .collect();
    format!("{path}?{}", query.join("&"))
}

/// A query parameter's name as the application reads it (`pass%77ord` is `password`); the raw
/// name when it is not valid percent-encoded UTF-8.
fn percent_decoded(name: &str) -> std::borrow::Cow<'_, str> {
    if !name.contains(['%', '+']) {
        return std::borrow::Cow::Borrowed(name);
    }
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|byte| (*byte as char).to_digit(16));
        match bytes[index] {
            b'%' => match (hex(index + 1), hex(index + 2)) {
                (Some(high), Some(low)) => {
                    out.push((high * 16 + low) as u8);
                    index += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8(out).map_or(std::borrow::Cow::Borrowed(name), std::borrow::Cow::Owned)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn keys() -> Redaction {
        Redaction::default()
    }

    #[test]
    fn values_of_secret_keys_are_hidden_at_any_depth() {
        let mut record = LogRecord {
            context: Some(json!({
                "API_Token": "abc",
                "order": 42,
                "users": [{ "password": "hunter2", "name": "Ada" }],
            })),
            ..LogRecord::default()
        };

        redact(&mut record, &keys());

        assert_eq!(
            record.context,
            Some(json!({
                "API_Token": MASK,
                "order": 42,
                "users": [{ "password": MASK, "name": "Ada" }],
            }))
        );
    }

    #[test]
    fn secret_query_parameters_are_hidden() {
        let mut record = LogRecord {
            uri: Some("GET /a?page=2&access_token=abc&flag".to_owned()),
            ..LogRecord::default()
        };

        redact(&mut record, &keys());

        assert_eq!(
            record.uri.as_deref(),
            Some("GET /a?page=2&access_token=********&flag")
        );
    }

    #[test]
    fn percent_encoded_parameter_names_are_decoded_before_matching() {
        let mut record = LogRecord {
            uri: Some("/a?pass%77ord=x&q=%ZZ&ok=1".to_owned()),
            ..LogRecord::default()
        };

        redact(&mut record, &keys());

        assert_eq!(
            record.uri.as_deref(),
            Some("/a?pass%77ord=********&q=%ZZ&ok=1")
        );
    }

    #[test]
    fn every_free_form_field_is_covered_and_the_keys_are_configurable() {
        let secret = || Some(json!({ "pin": "1234", "password": "kept" }));
        let mut record = LogRecord {
            extra: secret(),
            request_input: secret(),
            job_props: secret(),
            measures: secret(),
            uri: Some("/no-query".to_owned()),
            ..LogRecord::default()
        };

        redact(
            &mut record,
            &Redaction::new(false, &["PIN".to_owned()], false),
        );

        let hidden = Some(json!({ "pin": MASK, "password": "kept" }));
        assert_eq!(record.extra, hidden);
        assert_eq!(record.request_input, hidden);
        assert_eq!(record.job_props, hidden);
        assert_eq!(record.measures, hidden);
        assert_eq!(record.uri.as_deref(), Some("/no-query"));

        record.extra = secret();
        redact(&mut record, &Redaction::new(false, &[], false));
        assert_eq!(record.extra, secret());
    }

    #[test]
    fn payment_one_time_codes_and_cashier_columns_are_hidden_by_default() {
        let mut record = LogRecord {
            request_input: Some(json!({
                "type": "payment_intent.succeeded",
                "data": { "object": {
                    "amount": 1200,
                    "payment_method_details": { "card": { "last4": "4242", "exp_month": 12 } },
                    "billing_details": { "email": "ada@example.com" },
                    "receipt_email": "ada@example.com",
                } },
            })),
            context: Some(json!({
                "user": { "id": 7, "pm_type": "visa", "pm_last_four": "4242", "stripe_id": "cus_1" },
                "otp": "123456",
                "shipping": "express",
                "note": "card 4242 4242 4242 4242 on file",
            })),
            ..LogRecord::default()
        };

        redact(&mut record, &keys());

        assert_eq!(
            record.request_input,
            Some(json!({
                "type": "payment_intent.succeeded",
                "data": { "object": {
                    "amount": 1200,
                    "payment_method_details": MASK,
                    "billing_details": MASK,
                    "receipt_email": MASK,
                } },
            }))
        );
        assert_eq!(
            record.context,
            Some(json!({
                "user": { "id": 7, "pm_type": MASK, "pm_last_four": MASK, "stripe_id": MASK },
                "otp": MASK,
                "shipping": "express",
                "note": "card ******** on file",
            }))
        );
    }

    #[test]
    fn the_value_detectors_can_be_turned_off() {
        let mut record = LogRecord {
            context: Some(json!({ "note": "4242 4242 4242 4242" })),
            ..LogRecord::default()
        };

        redact(&mut record, &Redaction::new(true, &[], false));

        assert_eq!(
            record.context,
            Some(json!({ "note": "4242 4242 4242 4242" }))
        );
    }
}
