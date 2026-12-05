// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

/// Shared time utilities: Unix timestamp conversion and ISO 8601 formatting.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Convert a SystemTime to Unix timestamp (seconds since epoch).
pub fn system_time_to_unix_secs(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| {
            tracing::warn!("system time before UNIX_EPOCH, using 0");
            Duration::ZERO
        })
        .as_secs() as i64
}

/// Proleptic-Gregorian `(year, month, day)` for a day count since the Unix
/// epoch (Howard Hinnant's `civil_from_days`, the inverse of the
/// `days_from_civil` used by the filter parser). Constant time for any input.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Convert Unix timestamp to ISO 8601 format (RFC 3339).
pub fn format_iso8601(timestamp: i64) -> String {
    const SECONDS_PER_DAY: i64 = 86400;

    let days = timestamp.div_euclid(SECONDS_PER_DAY);
    let remaining = timestamp.rem_euclid(SECONDS_PER_DAY);
    let hours = remaining / 3600;
    let minutes = (remaining % 3600) / 60;
    let seconds = remaining % 60;
    let (year, month, day) = civil_from_days(days);

    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_epoch_and_known_dates() {
        assert_eq!(format_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_iso8601(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn formats_negative_timestamps() {
        assert_eq!(format_iso8601(-1), "1969-12-31T23:59:59Z");
        assert_eq!(format_iso8601(-86_400 * 365), "1969-01-01T00:00:00Z");
    }

    #[test]
    fn extreme_timestamps_return_promptly() {
        let _ = format_iso8601(i64::MAX);
        let _ = format_iso8601(i64::MIN);
    }
}
