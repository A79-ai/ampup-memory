//! Dates as the exports write them, to and from microseconds since the epoch (what the engine's `occurred_at`
//! takes), with no time-zone database: RFC 3339 / ISO 8601 stamps carry their own offset, and epoch seconds none.

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of `days` since 1970-01-01: (year, month, day).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// An ISO 8601 / RFC 3339 date or time: `2024-03-14`, `2024-03-14T09:12`, `2024-03-14 09:12:33.123456Z`,
/// `2024-03-14T09:12:33+02:00`. A time with no offset is read as UTC. None where it isn't one.
pub fn parse(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        t.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| t.parse().ok())?
    };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    if civil_from_days(days) != (y, mo, d) {
        return None;
    }
    let mut micros = days * 86_400 * 1_000_000;
    let rest = &s[10..];
    if rest.is_empty() {
        return Some(micros);
    }
    let rest = rest.strip_prefix(['T', 't', ' '])?;
    let rb = rest.as_bytes();
    if rb.len() < 5 || rb[2] != b':' {
        return None;
    }
    let two = |t: &str| -> Option<i64> {
        (t.len() == 2 && t.bytes().all(|c| c.is_ascii_digit())).then(|| t.parse().ok())?
    };
    let (h, mi) = (two(&rest[0..2])?, two(&rest[3..5])?);
    let mut i = 5;
    let mut sec = 0;
    let mut frac = 0;
    if rb.get(5) == Some(&b':') {
        sec = two(rest.get(6..8)?)?;
        i = 8;
        if matches!(rb.get(8), Some(b'.') | Some(b',')) {
            let digits: String = rest[9..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            i = 9 + digits.len();
            let six: String = digits
                .chars()
                .chain(std::iter::repeat('0'))
                .take(6)
                .collect();
            frac = six.parse().ok()?;
        }
    }
    if h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    micros += ((h * 60 + mi) * 60 + sec) * 1_000_000 + frac;
    let zone = rest[i..].trim();
    let offset = match zone {
        "" | "Z" | "z" => 0,
        z if z.starts_with(['+', '-']) => {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let z = z[1..].replace(':', "");
            if z.len() != 4 {
                return None;
            }
            sign * (two(&z[0..2])? * 60 + two(&z[2..4])?)
        }
        _ => return None,
    };
    Some(micros - offset * 60 * 1_000_000)
}

/// Seconds since the epoch (as a float, as ChatGPT writes them) in microseconds; None for a missing, zero or
/// absurd value.
pub fn from_epoch_secs(v: &serde_json::Value) -> Option<i64> {
    let s = v.as_f64()?;
    (s > 0.0 && s < 1e11).then(|| (s * 1e6).round() as i64)
}

/// `2024-03-14 09:12 UTC`.
pub fn minute(us: i64) -> String {
    let (date, h, m) = split(us);
    format!("{date} {h:02}:{m:02} UTC")
}

/// `2024-03-14`.
pub fn day(us: i64) -> String {
    split(us).0
}

fn split(us: i64) -> (String, i64, i64) {
    let secs = us.div_euclid(1_000_000);
    let days = secs.div_euclid(86_400);
    let in_day = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    (
        format!("{y:04}-{m:02}-{d:02}"),
        in_day / 3600,
        in_day / 60 % 60,
    )
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn parse_rejects_nonexistent_calendar_dates() {
        assert_eq!(parse("2026-02-31"), None);
        assert_eq!(parse("2026-04-31"), None);
        assert_eq!(parse("2026-02-29"), None);
        assert!(parse("2024-02-29").is_some());
        assert!(parse("2026-01-31").is_some());
        assert!(parse("2024-03-14T09:12:33+02:00").is_some());
    }
}
