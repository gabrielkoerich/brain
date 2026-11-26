use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn now_utc() -> String {
    format_utc(now_secs())
}

pub fn format_utc(secs: u64) -> String {
    let days = secs / 86_400;
    let tod = secs % 86_400;
    let (year, month, day) = civil_from_days(i64::try_from(days).unwrap_or(0));
    let hour = tod / 3_600;
    let minute = (tod % 3_600) / 60;
    let second = tod % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant's `civil_from_days`, from a Unix epoch day number
pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    (
        i32::try_from(year).unwrap_or(if year < 0 { i32::MIN } else { i32::MAX }),
        u32::try_from(month).expect("month is 1 to 12"),
        u32::try_from(day).expect("day is 1 to 31"),
    )
}

/// The inverse of `civil_from_days`
pub fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from((month + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn today() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    i64::try_from(secs / 86_400).unwrap_or(0)
}

pub fn today_date() -> String {
    now_utc().chars().take(10).collect()
}

pub fn parse_day(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i32 = text.get(0..4)?.parse().ok()?;
    let month: u32 = text.get(5..7)?.parse().ok()?;
    let day: u32 = text.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(days_from_civil(year, month, day))
}

pub fn format_day(days: i64) -> String {
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Seconds since the epoch of an RFC 3339 stamp, or of a bare date at midnight UTC
pub(crate) fn stamp_secs(stamp: &str) -> Option<u64> {
    let stamp = stamp.trim();
    let digits = |from: usize, to: usize| {
        let part = stamp.get(from..to)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse::<u32>().ok())
            .flatten()
    };
    let bytes = stamp.as_bytes();
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    let year = i32::try_from(digits(0, 4)?).ok()?;
    let (month, day) = (digits(5, 7)?, digits(8, 10)?);
    let mut secs = days_from_civil(year, month, day) * 86_400;
    if stamp.len() > 10 {
        if !matches!(bytes[10], b'T' | b't' | b' ') || bytes.get(13) != Some(&b':') {
            return None;
        }
        let (hour, minute) = (digits(11, 13)?, digits(14, 16)?);
        let mut at = 16;
        let second = if bytes.get(16) == Some(&b':') {
            at = 19;
            digits(17, 19)?
        } else {
            0
        };
        if bytes.get(at) == Some(&b'.') {
            at += 1;
            while bytes.get(at).is_some_and(u8::is_ascii_digit) {
                at += 1;
            }
        }
        let offset = match &stamp[at..] {
            "" | "Z" | "z" => 0,
            zone => {
                let sign = match zone.as_bytes()[0] {
                    b'+' => 1,
                    b'-' => -1,
                    _ => return None,
                };
                let hours = zone.get(1..3)?.parse::<i64>().ok()?;
                let minutes = zone.get(4..6).map_or(Some(0), |m| m.parse::<i64>().ok())?;
                sign * (hours * 3_600 + minutes * 60)
            }
        };
        secs += i64::from(hour * 3_600 + minute * 60 + second) - offset;
    }
    u64::try_from(secs).ok()
}

/// `YYYY-MM-DD HH:MM` in UTC
pub(crate) fn minute_utc(secs: u64) -> String {
    format_utc(secs).get(..16).unwrap_or("").replace('T', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_days_roundtrip_unix_epoch() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(format_day(0), "1970-01-01");
        assert_eq!(parse_day("2026-10-29"), Some(days_from_civil(2026, 10, 29)));
        assert_eq!(format_day(days_from_civil(2026, 10, 29)), "2026-10-29");
        assert_eq!(
            parse_day("2026-10-29T16:44:41Z"),
            Some(days_from_civil(2026, 10, 29))
        );
        assert!(parse_day("nope").is_none());
    }

    #[test]
    fn stamps_read_as_utc_seconds_whatever_their_zone() {
        let utc = stamp_secs("2026-11-18T14:49:00Z").unwrap();
        assert_eq!(minute_utc(utc), "2026-11-18 14:49");
        assert_eq!(stamp_secs("2026-11-18T11:49:00.5-03:00"), Some(utc));
        assert_eq!(stamp_secs("2026-11-18 14:49"), Some(utc));
        assert_eq!(stamp_secs("2026-11-18"), Some(utc - (14 * 3_600 + 49 * 60)));
        for bad in ["", "yesterday", "2026-11-18T14", "2026-11-18T14:49:00Q"] {
            assert_eq!(stamp_secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn formats_known_instants() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_761_696_000), "2025-10-29T00:00:00Z");
        assert_eq!(format_utc(1_793_232_061), "2026-10-29T00:01:01Z");
    }

    #[test]
    fn days_from_civil_inverts_civil_from_days() {
        for z in [-1, 0, 19_782, 20_756] {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
    }

    #[test]
    fn handles_leap_days() {
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    #[test]
    fn now_is_after_the_plan_was_written() {
        assert!(now_secs() > 1_761_696_000);
        assert!(now_utc().ends_with('Z'));
    }
}
