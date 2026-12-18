//! `contract/redaction.json` is the list every agent hides by default; this checks the Rust
//! copy (`owlogs_protocol::redaction`) against it, with its cases.

use owlogs_protocol::redaction::{self, KeyMatcher, MASK, SEGMENTS, SUBSTRINGS};
use serde_json::Value;

fn contract() -> Value {
    let path = format!("{}/contract/redaction.json", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{path}: {error}"))
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item.as_str().expect("a string"))
        .collect()
}

#[test]
fn the_rust_lists_are_the_contract_lists() {
    let file = contract();
    assert_eq!(file["mask"], MASK);
    assert_eq!(strings(&file["substrings"]), SUBSTRINGS);
    assert_eq!(strings(&file["segments"]), SEGMENTS);
}

#[test]
fn every_key_case_is_judged_as_the_contract_says() {
    let file = contract();
    let matcher = KeyMatcher::builtin();
    for key in strings(&file["cases"]["masked"]) {
        assert!(matcher.is_sensitive(key), "{key} should be hidden");
    }
    for key in strings(&file["cases"]["kept"]) {
        assert!(!matcher.is_sensitive(key), "{key} should be kept");
    }
}

#[test]
fn every_value_case_is_scrubbed_as_the_contract_says() {
    let file = contract();
    for case in file["value_cases"].as_array().expect("a list") {
        let input = case["in"].as_str().expect("in");
        let expected = case["out"].as_str().expect("out");
        let scrubbed = redaction::scrub(input);
        assert_eq!(scrubbed.as_deref().unwrap_or(input), expected, "{input}");
    }
}
