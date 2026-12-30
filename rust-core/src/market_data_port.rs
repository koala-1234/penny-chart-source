//! The part of market-data/{sources,merge,coverage}.cjs that yahoo_daily and breadth_universe need: which market a symbol
//! belongs to, the trading day of a stored candle in its market's time zone, and the last complete session. Included with
//! `#[path]` by both modules (market-data/*.cjs themselves stay as they are). Needs the `jiff` crate (feature history_store).
#![allow(dead_code)]
use jiff::{tz::TimeZone, Timestamp};
use std::sync::OnceLock;

#[path = "stage2_util.rs"]
mod util;

/// KOREAN = /^\d[0-9A-Z]{5}$|^KOSPI$|^KOSDAQ$/ on the upper-cased symbol
pub fn market_of(symbol: &str) -> &'static str {
    let s = symbol.to_uppercase();
    let b = s.as_bytes();
    let code = b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase());
    if code || s == "KOSPI" || s == "KOSDAQ" { "KR" } else { "US" }
}

fn zone(market: &str) -> &'static TimeZone {
    static Z: OnceLock<(TimeZone, TimeZone)> = OnceLock::new();
    let (seoul, ny) = Z.get_or_init(|| (TimeZone::get("Asia/Seoul").unwrap_or(TimeZone::UTC), TimeZone::get("America/New_York").unwrap_or(TimeZone::UTC)));
    if market == "KR" { seoul } else { ny }
}

fn local(ms: f64, market: &str) -> Option<jiff::Zoned> {
    if !ms.is_finite() {
        return None;
    }
    Some(Timestamp::from_millisecond(ms.floor() as i64).ok()?.to_zoned(zone(market).clone()))
}

/// dayKey(): `YYYY-MM-DD` of the instant in the market's time zone (None where Intl would throw "Invalid time value")
pub fn day_key(ms: f64, market: &str) -> Option<String> {
    let z = local(ms, market)?;
    Some(format!("{:04}-{:02}-{:02}", z.year(), z.month(), z.day()))
}

/// candleDay(): a label at midnight of its own offset names that calendar day; anything else is read in the market's zone.
/// `ms` is Date.parse(timestamp) done by the caller (NaN when unparseable).
pub fn candle_day(timestamp: &str, ms: f64, market: &str) -> Option<String> {
    if let Some(d) = midnight_label(timestamp) {
        return Some(d);
    }
    day_key(ms, market)
}

/// /^(\d{4}-\d{2}-\d{2})T00:00(?::00(?:\.0+)?)?(?:Z|[+-]\d{2}:?\d{2})$/
fn midnight_label(t: &str) -> Option<String> {
    let b = t.as_bytes();
    let d = |i: usize| b.get(i).map_or(false, |c| c.is_ascii_digit());
    if b.len() < 17 || !(0..4).all(d) || b[4] != b'-' || !(5..7).all(d) || b[7] != b'-' || !(8..10).all(d) || &b[10..16] != b"T00:00" {
        return None;
    }
    let mut i = 16;
    if b.get(i) == Some(&b':') {
        if b.get(i + 1..i + 3) != Some(b"00") {
            return None;
        }
        i += 3;
        if b.get(i) == Some(&b'.') {
            let s = i + 1;
            let mut j = s;
            while b.get(j) == Some(&b'0') { j += 1; }
            if j == s { return None; }
            i = j;
        }
    }
    let rest = &b[i..];
    let ok = rest == b"Z"
        || (rest.len() == 5 && (rest[0] == b'+' || rest[0] == b'-') && rest[1..].iter().all(|c| c.is_ascii_digit()))
        || (rest.len() == 6 && (rest[0] == b'+' || rest[0] == b'-') && rest[3] == b':' && rest[1..3].iter().all(|c| c.is_ascii_digit()) && rest[4..].iter().all(|c| c.is_ascii_digit()));
    ok.then(|| t[..10].to_string())
}

fn dow(day: &str) -> i64 {
    // 0 = Sunday, like getUTCDay()
    let (y, m, d) = (day[0..4].parse().unwrap_or(1970), day[5..7].parse().unwrap_or(1), day[8..10].parse().unwrap_or(1));
    (util::days_from_civil(y, m, d) + 4).rem_euclid(7)
}

fn weekday(day: &str) -> bool {
    !matches!(dow(day), 0 | 6)
}

fn add_days(day: &str, n: i64) -> String {
    let (y, m, d) = (day[0..4].parse().unwrap_or(1970), day[5..7].parse().unwrap_or(1), day[8..10].parse().unwrap_or(1));
    let (y, m, d) = util::civil_from_days(util::days_from_civil(y, m, d) + n);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

/// lastSession(): the newest complete session date. Today counts once the market has closed and the daily bar settled
/// (US 17:00 New York, KR 16:30 Seoul).
pub fn last_session(market: &str, now: f64) -> Option<String> {
    let z = local(now, market)?;
    let today = format!("{:04}-{:02}-{:02}", z.year(), z.month(), z.day());
    let closed = if market == "KR" { 1630 } else { 1700 };
    let minute = z.hour() as i64 * 100 + z.minute() as i64;
    let mut d = if minute >= closed && weekday(&today) { today } else { add_days(&today, -1) };
    while !weekday(&d) {
        d = add_days(&d, -1);
    }
    Some(d)
}
