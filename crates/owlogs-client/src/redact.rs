//! Hides the values whose key looks like a secret before a row leaves the
//! application, with the key patterns of the PHP agent.

use owlogs_protocol::LogRecord;
use serde_json::Value;

const MASK: &str = "********";

/// A key holding one of these, whatever its case, has its value hidden.
pub const DEFAULT_KEYS: [&str; 8] = [
    "password",
    "secret",
    "token",
    "key",
    "authorization",
    "cookie",
    "credit_card",
    "two_factor",
];

pub(crate) fn redact(record: &mut LogRecord, keys: &[String]) {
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
        hide(value, keys);
    }
    if let Some(uri) = &mut record.uri {
        *uri = hide_query(uri, keys);
    }
}

fn sensitive(name: &str, keys: &[String]) -> bool {
    let name = name.to_lowercase();
    keys.iter().any(|key| name.contains(&key.to_lowercase()))
}

fn hide(value: &mut Value, keys: &[String]) {
    match value {
        Value::Object(map) => {
            for (name, item) in map.iter_mut() {
                if sensitive(name, keys) {
                    *item = Value::from(MASK);
                } else {
                    hide(item, keys);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| hide(item, keys)),
        _ => {}
    }
}

fn hide_query(uri: &str, keys: &[String]) -> String {
    let Some((path, query)) = uri.split_once('?') else {
        return uri.to_owned();
    };
    let query: Vec<String> = query
        .split('&')
        .map(|part| match part.split_once('=') {
            Some((name, _)) if sensitive(name, keys) => format!("{name}={MASK}"),
            _ => part.to_owned(),
        })
        .collect();
    format!("{path}?{}", query.join("&"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn keys() -> Vec<String> {
        DEFAULT_KEYS.map(str::to_owned).to_vec()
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

        redact(&mut record, &["PIN".to_owned()]);

        let hidden = Some(json!({ "pin": MASK, "password": "kept" }));
        assert_eq!(record.extra, hidden);
        assert_eq!(record.request_input, hidden);
        assert_eq!(record.job_props, hidden);
        assert_eq!(record.measures, hidden);
        assert_eq!(record.uri.as_deref(), Some("/no-query"));

        record.extra = secret();
        redact(&mut record, &[]);
        assert_eq!(record.extra, secret());
    }
}
