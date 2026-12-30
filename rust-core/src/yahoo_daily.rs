//! Port of the date logic of yahoo-daily.cjs (with market-data/{sources,merge,coverage}.cjs, which stay untouched): which
//! market a symbol is in, its newest complete session, the trading day of a stored candle, and the "complete bars only"
//! filter. The collector itself (state file, retries, the injected fetchDaily / ensure / store) stays in the proxy.
//! Needs the `jiff` crate (feature history_store) for the New York / Seoul calendar days.
use anyhow::{anyhow, Result};
use serde_json::Value;

#[path = "prefs_jsjson.rs"]
mod js;
#[path = "market_data_port.rs"]
mod market;
#[path = "stage2_util.rs"]
mod util;

pub use market::{last_session, market_of};

const INVALID: &str = "Invalid time value";

/// nyDate(): New York calendar day of an instant
pub fn ny_date(ms: f64) -> Result<String> {
    market::day_key(ms, "US").ok_or_else(|| anyhow!(INVALID))
}

/// dayOf(): trading day of a candle's timestamp in its own market
pub fn day_of(timestamp: &Value, market: &str) -> Result<String> {
    let text = js::to_js_string(timestamp);
    let ms = match timestamp { Value::String(s) => util::parse_date(s), _ => util::parse_date(&text) };
    market::candle_day(&text, ms, market).ok_or_else(|| anyhow!(INVALID))
}

/// For each candle timestamp: is its trading day on or before `done` (the last complete session)?
/// Also returns the trading day of the last kept candle.
pub fn complete_flags(timestamps: &[Value], market: &str, done: &str) -> Result<(Vec<bool>, Option<String>)> {
    let mut flags = Vec::with_capacity(timestamps.len());
    let mut latest = None;
    for t in timestamps {
        let d = day_of(t, market)?;
        let keep = d.as_str() <= done;
        if keep {
            latest = Some(d);
        }
        flags.push(keep);
    }
    Ok((flags, latest))
}
