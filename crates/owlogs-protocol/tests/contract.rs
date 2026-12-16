//! The contract files in `contract/` are shared by every agent (PHP, Rust, Go) and
//! by the server's end-to-end test. This checks them against the Rust protocol.
//!
//! `contract/generated/*.json` hold the batches each agent really produces; they
//! are rewritten by the agents' own tests (see `agents/TESTING.md`), never by hand.

use owlogs_protocol::limits::{self, fit_columns, text_columns};
use owlogs_protocol::{IngestBatch, LogRecord, MAX_LOGS_PER_REQUEST, validate_row};
use serde_json::{Value, json};

fn contract(name: &str) -> Value {
    let path = format!("{}/contract/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{path}: {error}"))
}

#[test]
fn limits_json_lists_exactly_the_columns_of_limits_rs() {
    let mut row = LogRecord::default();
    let mut expected = serde_json::Map::new();
    for (name, _, limit) in text_columns(&mut row) {
        expected.insert(name.to_owned(), json!(limit));
    }
    expected.insert("level_name".to_owned(), json!(limits::LEVEL_NAME));

    let file = contract("limits.json");
    assert_eq!(file["text_columns"], Value::Object(expected));
    assert_eq!(file["max_logs_per_request"], json!(MAX_LOGS_PER_REQUEST));
    assert_eq!(
        file["required_fields"],
        json!(["message", "level_name", "logged_at"])
    );
}

#[test]
fn every_case_is_judged_as_the_file_says() {
    let cases = contract("rows.json");
    for case in cases.as_array().expect("an array of cases") {
        let name = case["name"].as_str().expect("a name");
        let row: LogRecord = serde_json::from_value(case["row"].clone()).expect(name);

        match (case["valid"].as_bool().expect(name), validate_row(0, &row)) {
            (true, Ok(())) => {}
            (false, Err(error)) => {
                assert_eq!(Some(error.field.as_str()), case["field"].as_str(), "{name}")
            }
            (true, Err(error)) => panic!("{name}: should be valid, got {error:?}"),
            (false, Ok(())) => panic!("{name}: should be refused"),
        }
    }
}

#[test]
fn the_batches_the_agents_produce_are_valid_and_already_fit_the_columns() {
    for file in [
        "generated/php-agent.json",
        "generated/rust-client.json",
        "generated/go-agent.json",
    ] {
        let batch: IngestBatch = serde_json::from_value(contract(file)).expect(file);

        assert!(!batch.logs.is_empty(), "{file} has no row");
        assert!(batch.logs.len() <= MAX_LOGS_PER_REQUEST, "{file}");
        for (index, row) in batch.logs.iter().enumerate() {
            validate_row(index, row).unwrap_or_else(|error| panic!("{file}: {error:?}"));

            let mut fitted = row.clone();
            fit_columns(&mut fitted);
            assert_eq!(
                &fitted, row,
                "{file} row {index}: a column is longer than the server accepts"
            );
        }
    }
}
