//! `Y-m-d H:i:s.v` in UTC, the PHP agent's `logged_at` format, without a date crate.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_utc() -> String {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format_unix_millis(elapsed.as_millis() as i64)
}

pub fn format_unix_millis(millis: i64) -> String {
    let seconds = millis.div_euclid(1000);
    let millis = millis.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);

    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}.{millis:03}",
        second_of_day / 3600,
        second_of_day % 3600 / 60,
        second_of_day % 60
    )
}

/// Seconds since the epoch of an HTTP date in IMF-fixdate form
/// (`Wed, 21 Oct 2026 07:28:00 GMT`), as `Retry-After` may carry.
pub fn parse_http_date(value: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut parts = value.trim().split_ascii_whitespace();
    let _weekday = parts.next()?;
    let day: u32 = parts.next()?.parse().ok()?;
    let month_name = parts.next()?;
    let month = MONTHS.iter().position(|name| *name == month_name)? as u32 + 1;
    let year: i64 = parts.next()?.parse().ok()?;
    let mut clock = parts
        .next()?
        .split(':')
        .map(|part| part.parse::<i64>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    // The header comes from the network: unbounded numbers would overflow below.
    if parts.next()? != "GMT"
        || !(1..=9999).contains(&year)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Seconds since the epoch, now.
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Howard Hinnant's `days_from_civil`.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let month = i64::from(month);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::{format_unix_millis, parse_http_date};

    #[test]
    fn parses_an_http_date() {
        assert_eq!(
            parse_http_date("Sun, 13 Dec 2026 10:00:01 GMT"),
            Some(1_797_156_001)
        );
        assert_eq!(
            parse_http_date("Tue, 29 Feb 2000 00:00:00 GMT"),
            Some(951_782_400)
        );
        assert_eq!(parse_http_date("120"), None);
        assert_eq!(parse_http_date("Sun, 13 Foo 2026 10:00:01 GMT"), None);
        assert_eq!(parse_http_date("Sun, 13 Dec 2026 10:00:01 CET"), None);
    }

    #[test]
    fn formats_like_php() {
        assert_eq!(format_unix_millis(0), "1970-01-01 00:00:00.000");
        assert_eq!(
            format_unix_millis(1_797_156_001_123),
            "2026-12-13 10:00:01.123"
        );
        assert_eq!(
            format_unix_millis(951_782_400_000),
            "2000-02-29 00:00:00.000"
        );
    }

    #[test]
    fn an_http_date_out_of_range_is_refused() {
        for date in [
            "",
            "Mon,",
            "Mon, 1 Jan",
            "Mon, x Jan 2026 00:00:00 GMT",
            "Mon, 0 Jan 2026 00:00:00 GMT",
            "Mon, 32 Jan 2026 00:00:00 GMT",
            "Mon, 1 Jan 2026 24:00:00 GMT",
            "Mon, 1 Jan 2026 00:60:00 GMT",
            "Mon, 1 Jan 2026 00:00:61 GMT",
            "Mon, 1 Jan 2026 00:00 GMT",
            "Mon, 1 Jan 2026 00:00:00",
            "Mon, 1 Jan 2026 -9223372036854775808:00:00 GMT",
            "Mon, 1 Jan 2026 00:-9223372036854775808:00 GMT",
            "Mon, 1 Jan 9223372036854775807 00:00:00 GMT",
            "Mon, 1 Jan -9223372036854775808 00:00:00 GMT",
        ] {
            assert_eq!(parse_http_date(date), None, "{date}");
        }
    }
}
