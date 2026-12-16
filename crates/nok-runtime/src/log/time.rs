//! Timestamps of log entries: RFC 3339 in UTC with nine fraction digits, such
//! as `2026-12-16T01:02:03.123456789Z`. kubelet reads them as Go's
//! `RFC3339Nano`, which takes any number of fraction digits; a fixed width
//! keeps entries sortable as text.

use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds in a day.
const DAY: u64 = 86_400;

/// `time` as an entry timestamp; times before 1970 are written as 1970.
pub fn format(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let (year, month, day) = civil(secs / DAY);
    let of_day = secs % DAY;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:09}Z",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60,
        since.subsec_nanos()
    )
}

/// The current time as an entry timestamp.
pub fn now() -> String {
    format(SystemTime::now())
}

/// Year, month and day of `days` since 1970-01-01, in the proleptic
/// Gregorian calendar (Howard Hinnant's `civil_from_days`).
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn at(secs: u64, nanos: u32) -> String {
        format(UNIX_EPOCH + Duration::new(secs, nanos))
    }

    #[test]
    fn known_times() {
        assert_eq!(at(0, 0), "1970-01-01T00:00:00.000000000Z");
        assert_eq!(at(951_782_400, 5), "2000-02-29T00:00:00.000000005Z");
        assert_eq!(
            at(1_798_000_000, 123_456_789),
            "2026-12-23T04:26:40.123456789Z"
        );
        // The last second of a leap year; 2100 is not one.
        assert_eq!(
            at(1_861_919_999, 999_999_999),
            "2028-12-31T23:59:59.999999999Z"
        );
        assert_eq!(at(4_107_542_400, 0), "2100-03-01T00:00:00.000000000Z");
    }

    #[test]
    fn before_1970_is_1970() {
        let before = UNIX_EPOCH - Duration::from_secs(10);
        assert_eq!(format(before), "1970-01-01T00:00:00.000000000Z");
    }

    #[test]
    fn every_day_follows_the_last() {
        // Over 1970..2400: each day is the day after the one before it.
        let mut last = civil(0);
        assert_eq!(last, (1970, 1, 1));
        for days in 1..157_000 {
            let today = civil(days);
            let (y, m, d) = last;
            let next_month = if m == 12 {
                (y + 1, 1, 1)
            } else {
                (y, m + 1, 1)
            };
            assert!(
                today == (y, m, d + 1) || today == next_month,
                "{last:?} -> {today:?}"
            );
            let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
            let length = match m {
                2 if leap => 29,
                2 => 28,
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            if today == next_month {
                assert_eq!(d, length, "{last:?}");
            }
            last = today;
        }
    }
}
