use serde::{Deserialize, Serialize};

use crate::LogRecord;

/// Why one row of a batch was dropped. Unlike the PHP endpoint, a bad row never
/// rejects the whole batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowError {
    pub index: usize,
    pub field: String,
    pub reason: String,
}

/// Checks the fields a row cannot be stored without. Over-long optional fields
/// are not errors: the server shortens them.
pub fn validate_row(index: usize, row: &LogRecord) -> Result<(), RowError> {
    let missing = |field: &str| RowError {
        index,
        field: field.to_owned(),
        reason: "required".to_owned(),
    };

    if row.message.trim().is_empty() {
        return Err(missing("message"));
    }
    if row.level_name.trim().is_empty() {
        return Err(missing("level_name"));
    }
    if row.logged_at.trim().is_empty() {
        return Err(missing("logged_at"));
    }
    if !is_timestamp(&row.logged_at, current_year()) {
        return Err(RowError {
            index,
            field: "logged_at".to_owned(),
            reason: format!(
                "not a timestamp between {MIN_YEAR} and next year (YYYY-MM-DD[ HH:MM[:SS[.f]]][Z|±HH:MM], UTC)"
            ),
        });
    }

    Ok(())
}

/// Oldest accepted year: each month of `logged_at` creates a partition, so the
/// range is bounded (an API key could otherwise create thousands of them).
pub const MIN_YEAR: u32 = 2000;

fn current_year() -> u32 {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    // Average Gregorian year; off by at most a day around New Year, which the
    // "next year" margin absorbs.
    1970 + (seconds / 31_556_952) as u32
}

fn digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        2 if (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// A timestamp PostgreSQL casts without error, in an accepted year:
/// `YYYY-MM-DD`, then optionally `[ T]HH:MM[:SS[.fraction]]` and a zone
/// (`Z` or `±HH[:MM]`).
pub fn is_timestamp(value: &str, current_year: u32) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let (Some(year), Some(month), Some(day)) = (
        digits(&bytes[..4]),
        digits(&bytes[5..7]),
        digits(&bytes[8..10]),
    ) else {
        return false;
    };
    if !(MIN_YEAR..=current_year + 1).contains(&year)
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
    {
        return false;
    }

    let rest = &bytes[10..];
    if rest.is_empty() {
        return true;
    }
    if !matches!(rest[0], b' ' | b'T') || rest.len() < 6 || rest[3] != b':' {
        return false;
    }
    let (Some(hour), Some(minute)) = (digits(&rest[1..3]), digits(&rest[4..6])) else {
        return false;
    };
    if hour > 23 || minute > 59 {
        return false;
    }
    let mut rest = &rest[6..];
    if rest.first() == Some(&b':') {
        let Some(second) = rest.get(1..3).and_then(digits) else {
            return false;
        };
        if second > 59 {
            return false;
        }
        rest = &rest[3..];
        if rest.first() == Some(&b'.') {
            let fraction = rest[1..].iter().take_while(|b| b.is_ascii_digit()).count();
            if fraction == 0 {
                return false;
            }
            rest = &rest[1 + fraction..];
        }
    }
    is_zone(rest)
}

fn is_zone(rest: &[u8]) -> bool {
    match rest {
        [] | [b'Z'] => true,
        [b'+' | b'-', zone @ ..] => {
            let valid_hour = |hour: &[u8]| digits(hour).is_some_and(|hour| hour <= 14);
            let valid_minute = |minute: &[u8]| digits(minute).is_some_and(|minute| minute <= 59);
            match zone.len() {
                2 => valid_hour(zone),
                4 => valid_hour(&zone[..2]) && valid_minute(&zone[2..]),
                5 => zone[2] == b':' && valid_hour(&zone[..2]) && valid_minute(&zone[3..]),
                _ => false,
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> LogRecord {
        LogRecord {
            message: "Boom".into(),
            level: 400,
            level_name: "ERROR".into(),
            logged_at: "2026-12-13T10:00:00.000000+00:00".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_complete_row_is_valid() {
        assert!(validate_row(0, &row()).is_ok());
    }

    #[test]
    fn an_empty_message_is_reported_with_its_index() {
        let error = validate_row(
            3,
            &LogRecord {
                message: "  ".into(),
                ..row()
            },
        )
        .unwrap_err();

        assert_eq!(error.index, 3);
        assert_eq!(error.field, "message");
    }

    #[test]
    fn rows_from_the_php_agent_deserialize_and_unknown_fields_are_ignored() {
        let json = r#"{"message":"Boom","level":400,"level_name":"ERROR","logged_at":"2026-12-13",
            "context":{"a":1},"user_id":42,"something_new":true}"#;
        let row: LogRecord = serde_json::from_str(json).unwrap();

        assert_eq!(row.runtime(), "php");
        assert_eq!(row.user_id, Some(serde_json::json!(42)));
    }

    #[test]
    fn timestamps_postgres_would_refuse_are_invalid() {
        for valid in [
            "2026-12-13",
            "2026-12-13 10:00:01.123",
            "2026-12-13T10:00:01.000000+00:00",
            "2024-02-29T23:59:59Z",
            "2026-12-13 10:00",
            "2026-12-13 10:00:01-0530",
        ] {
            assert!(is_timestamp(valid, 2026), "{valid}");
        }
        for invalid in [
            "2026-02-31",
            "2025-02-29",
            "2026-12-13zzz",
            "2026-12-13 24:00:00",
            "2026-12-13 10:00:01.",
            "2026-13-01",
            "0000-01-01",
            "1999-12-31",
            "2028-01-01",
            "2026-12-13 10:00:01+99:00",
        ] {
            assert!(!is_timestamp(invalid, 2026), "{invalid}");
        }
    }

    #[test]
    fn a_logged_at_that_is_not_a_date_is_reported() {
        let mut bad = row();
        bad.logged_at = "yesterday".into();

        let error = validate_row(3, &bad).unwrap_err();

        assert_eq!((error.index, error.field.as_str()), (3, "logged_at"));
    }

    #[test]
    fn a_row_without_a_level_name_or_a_date_is_refused() {
        for (field, bad) in [
            (
                "level_name",
                LogRecord {
                    level_name: " ".into(),
                    ..row()
                },
            ),
            (
                "logged_at",
                LogRecord {
                    logged_at: String::new(),
                    ..row()
                },
            ),
        ] {
            let error = validate_row(1, &bad).unwrap_err();
            assert_eq!(
                (error.field.as_str(), error.reason.as_str()),
                (field, "required")
            );
        }
    }

    #[test]
    fn every_month_has_its_length() {
        for (date, valid) in [
            ("2026-01-31", true),
            ("2026-04-30", true),
            ("2026-04-31", false),
            ("2000-02-29", true),
            ("2026-02-00", false),
            ("2027-12-31", true),
        ] {
            assert_eq!(is_timestamp(date, 2026), valid, "{date}");
        }
    }

    #[test]
    fn each_part_of_a_timestamp_is_checked() {
        for invalid in [
            "202x-12-13",
            "2026/12/13",
            "2026-12-13_10:00",
            "2026-12-13 10",
            "2026-12-13 10-00",
            "2026-12-13 xx:00",
            "2026-12-13 10:60",
            "2026-12-13 10:00:6",
            "2026-12-13 10:00:60",
            "2026-12-13 10:00:00X",
            "2026-12-13 10:00:00+",
            "2026-12-13 10:00:00+1",
            "2026-12-13 10:00:00+15",
            "2026-12-13 10:00:00+10:60",
            "2026-12-13 10:00:00+10-00",
            "2026-12-13 10:00:00+100000",
        ] {
            assert!(!is_timestamp(invalid, 2026), "{invalid}");
        }
        for valid in [
            "2026-12-13T10:00Z",
            "2026-12-13 10:00:00+14",
            "2026-12-13 10:00:00+0530",
        ] {
            assert!(is_timestamp(valid, 2026), "{valid}");
        }
    }
}
