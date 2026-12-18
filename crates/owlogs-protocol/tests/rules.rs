//! The interception rules give the results of `contract/rules.json`, the cases the PHP and Go
//! agents are tested against too.

use owlogs_protocol::LogRecord;
use owlogs_protocol::rules::{HashPolicy, RuleSet, WireRule};
use serde::Deserialize;
use serde_json::{Map, Value};

const CONTRACT: &str = include_str!("../contract/rules.json");

#[derive(Deserialize)]
struct Contract {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    rules: Vec<WireRule>,
    row: Map<String, Value>,
    expected: Map<String, Value>,
}

const JSON_COLUMNS: [&str; 6] = [
    "context",
    "extra",
    "request_input",
    "job_props",
    "measures",
    "breadcrumbs",
];

fn record(row: &Map<String, Value>) -> LogRecord {
    let json = |name: &str| row.get(name).cloned();
    let text = |name: &str| row.get(name).and_then(Value::as_str).map(str::to_owned);

    LogRecord {
        context: json("context"),
        extra: json("extra"),
        request_input: json("request_input"),
        job_props: json("job_props"),
        measures: json("measures"),
        breadcrumbs: json("breadcrumbs"),
        uri: text("uri"),
        ip: text("ip"),
        user_agent: text("user_agent"),
        user_id: json("user_id"),
        ..LogRecord::default()
    }
}

/// The fields `row` named, as they are after the rules (a dropped fixed field is `null`).
fn fields(record: &LogRecord, row: &Map<String, Value>) -> Map<String, Value> {
    let text = |value: &Option<String>| value.clone().map_or(Value::Null, Value::String);
    let all = [
        ("context", record.context.clone().unwrap_or(Value::Null)),
        ("extra", record.extra.clone().unwrap_or(Value::Null)),
        (
            "request_input",
            record.request_input.clone().unwrap_or(Value::Null),
        ),
        ("job_props", record.job_props.clone().unwrap_or(Value::Null)),
        ("measures", record.measures.clone().unwrap_or(Value::Null)),
        (
            "breadcrumbs",
            record.breadcrumbs.clone().unwrap_or(Value::Null),
        ),
        ("uri", text(&record.uri)),
        ("ip", text(&record.ip)),
        ("user_agent", text(&record.user_agent)),
        ("user_id", record.user_id.clone().unwrap_or(Value::Null)),
    ];

    all.into_iter()
        .filter(|(name, _)| row.contains_key(*name))
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

#[test]
fn the_contract_covers_every_json_column() {
    let contract: Contract = serde_json::from_str(CONTRACT).expect("rules.json");
    for column in JSON_COLUMNS {
        assert!(
            contract
                .cases
                .iter()
                .any(|case| case.row.contains_key(column)),
            "no case uses {column}"
        );
    }
}

#[test]
fn the_rules_give_the_results_of_the_contract() {
    let contract: Contract = serde_json::from_str(CONTRACT).expect("rules.json");
    assert!(contract.cases.len() >= 15);

    for case in contract.cases {
        let (rules, _) = RuleSet::from_wire(&case.rules, HashPolicy::Skip);
        let mut row = record(&case.row);

        rules.apply(&mut row);

        assert_eq!(fields(&row, &case.row), case.expected, "{}", case.name);
    }
}
