//! Parsing for HTTP `Retry-After` values and HTTP-dates.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_unix_secs() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

/// Parses a `Retry-After` header value: delta-seconds (integer or fractional)
/// or an HTTP-date (IMF-fixdate, RFC 850, or asctime). HTTP-dates are converted
/// to a duration relative to the current wall clock, saturating at zero for
/// dates in the past.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            // Untrusted headers can carry floats far beyond `Duration`'s
            // representable range; treat overflow as an invalid value rather
            // than panicking inside `Duration::from_secs_f64`.
            return Duration::try_from_secs_f64(secs).ok();
        }
        return None;
    }
    let target = parse_http_date(trimmed)?;
    let now = now_unix_secs()?;
    let delta = target - now;
    Some(if delta > 0 {
        Duration::from_secs(delta as u64)
    } else {
        Duration::ZERO
    })
}

fn month_number(token: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    MONTHS
        .iter()
        .position(|m| token.eq_ignore_ascii_case(m))
        .map(|i| i as i64 + 1)
}

fn parse_time_of_day(token: &str) -> Option<i64> {
    let mut parts = token.split(':');
    let hours: i64 = parts.next()?.parse().ok()?;
    let minutes: i64 = parts.next()?.parse().ok()?;
    let seconds: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some()
        || !(0..=23).contains(&hours)
        || !(0..=59).contains(&minutes)
        || !(0..=60).contains(&seconds)
    {
        return None;
    }
    Some(hours * 3600 + minutes * 60 + seconds)
}

/// Days since the Unix epoch for a proleptic Gregorian civil date
/// (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn civil_to_unix(year: i64, month: i64, day: i64, time: &str) -> Option<i64> {
    // Bound the year to the four-digit range HTTP dates use so the civil-date
    // arithmetic below cannot overflow on hostile input, and reject days that
    // do not exist in the given month instead of rolling into the next month.
    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || !(1970..=9999).contains(&year)
    {
        return None;
    }
    let secs = parse_time_of_day(time)?;
    Some(days_from_civil(year, month, day) * 86_400 + secs)
}

/// Parses an HTTP-date into Unix seconds (UTC). Supports the three formats
/// servers actually send: IMF-fixdate, obsolete RFC 850, and asctime.
pub fn parse_http_date(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if let Some((_dow, rest)) = trimmed.split_once(',') {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        // IMF-fixdate: "06 Nov 1994 08:49:37 GMT"
        if parts.len() == 5 && parts[4].eq_ignore_ascii_case("GMT") {
            let day: i64 = parts[0].parse().ok()?;
            let month = month_number(parts[1])?;
            let year: i64 = parts[2].parse().ok()?;
            return civil_to_unix(year, month, day, parts[3]);
        }
        // RFC 850: "06-Nov-94 08:49:37 GMT"
        if parts.len() == 3 && parts[2].eq_ignore_ascii_case("GMT") {
            let mut date = parts[0].split('-');
            let day: i64 = date.next()?.parse().ok()?;
            let month = month_number(date.next()?)?;
            let short_year: i64 = date.next()?.parse().ok()?;
            if date.next().is_some() {
                return None;
            }
            let year = if short_year < 70 {
                2000 + short_year
            } else {
                1900 + short_year
            };
            return civil_to_unix(year, month, day, parts[1]);
        }
        return None;
    }
    // asctime: "Sun Nov  6 08:49:37 1994" (dow has no comma)
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 5 {
        let month = month_number(parts[1])?;
        let day: i64 = parts[2].parse().ok()?;
        let year: i64 = parts[4].parse().ok()?;
        return civil_to_unix(year, month, day, parts[3]);
    }
    None
}
