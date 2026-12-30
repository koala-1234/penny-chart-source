//! Port of history-store.cjs: gzip month chunks of 1m/1d candles, index.json v2, 15-minute rollups, pins, retention.
//!
//! Every disk format is the same as the JS file: chunk = gzip level 1 of `JSON.stringify(rows)` (rows are string-valued
//! candle objects), index.json = `JSON.stringify(index)` with insertion-ordered keys (serde_json `preserve_order`),
//! rollup month = gzip of `{ "15m": [[t,o,h,l,c,v,wickHigh,wickLow], ...] }`. Numbers are printed with ECMAScript rules
//! (`util::js_num`). Chunk file names use random uuids, so only the name pattern is stable; gzip bytes depend on the
//! deflate implementation, so tests compare decompressed content.
//!
//! Packs (the desktop app sets `packs`): a new daily series is hundreds of month files of about 1 KB, 200,000 of them after a quarter of an
//! hour of the first download, and macOS counts 17 KB written for each (it reports an app above 2.1 GB a day). With packs the months of one merge go into one `pack-<id>.bin`: the same gzip chunks one after the other. The index
//! names such a month as always, plus `"pack": "<id>", "at": <offset>`. Months written alone stay files; `unpacked` gives an export the
//! plain format back.
//!
//! Concurrency: JS serialised work per series key with promise queues; here every public operation takes the same key's
//! mutex. Lock order is always 1m series -> rollup series -> 1d series (merge/compact/build follow it), so nested calls
//! cannot deadlock. All functions are blocking; the napi layer runs them on the libuv thread pool.
pub mod util;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use util::*;

/// Error messages the proxy turns into the localized text (same keys as the JS `L10N` calls).
pub const E_CHECK: &str = "@@en103.main.histstore.check";
pub const E_UNIT: &str = "@@en103.main.histstore.unit";
pub const E_PATH: &str = "@@en103.main.histstore.path";

pub const MINUTE_RETAIN_MONTHS: u32 = 6;
pub const INTRADAY_KEEP_MONTHS: u32 = 24;
const FRESH_SEC: f64 = 16.0 * 60.0;
const MAX_CHUNK: usize = 80 * 1024 * 1024;

/// (quarterMonths, krMinuteDays) for storage level 1..3.
pub fn retention_of(level: i64) -> (i64, i64) {
    match level {
        2 => (60, 183),
        3 => (120, 366),
        _ => (24, 61),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// candles

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[allow(non_snake_case)]
pub struct Candle {
    pub timestamp: String,
    pub openPrice: String,
    pub highPrice: String,
    pub lowPrice: String,
    pub closePrice: String,
    pub volume: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
}

impl Candle {
    pub fn ms(&self) -> f64 {
        parse_date(&self.timestamp)
    }
    fn push_json(&self, out: &mut String) {
        out.push_str("{\"timestamp\":");
        push_json_str(out, &self.timestamp);
        out.push_str(",\"openPrice\":");
        push_json_str(out, &self.openPrice);
        out.push_str(",\"highPrice\":");
        push_json_str(out, &self.highPrice);
        out.push_str(",\"lowPrice\":");
        push_json_str(out, &self.lowPrice);
        out.push_str(",\"closePrice\":");
        push_json_str(out, &self.closePrice);
        out.push_str(",\"volume\":");
        push_json_str(out, &self.volume);
        if let Some(c) = &self.currency {
            out.push_str(",\"currency\":");
            push_json_str(out, c);
        }
        out.push('}');
    }
}

pub fn rows_json(rows: &[Candle]) -> String {
    let mut out = String::with_capacity(rows.len() * 140 + 2);
    out.push('[');
    for (i, c) in rows.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        c.push_json(&mut out);
    }
    out.push(']');
    out
}

/// The proxy sends non-finite numbers (which JSON cannot carry) as {"$n":"NaN"|"Infinity"|"-Infinity"}.
fn sentinel(v: &Value) -> Option<&str> {
    v.as_object().filter(|o| o.len() == 1).and_then(|o| o.get("$n")).and_then(|s| s.as_str())
}

/// The original candle as `JSON.stringify` would print it: sentinels become null.
fn desentinel(v: &Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.iter().map(desentinel).collect()),
        Value::Object(o) if sentinel(v).is_some() => {
            let _ = o;
            Value::Null
        }
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), desentinel(x))).collect()),
        other => other.clone(),
    }
}

/// `Number(x)` of a JSON value (what `valid()` does to incoming candle fields).
fn val_number(v: Option<&Value>) -> f64 {
    match v {
        Some(o) if sentinel(o).is_some() => js_to_number(sentinel(o).unwrap()),
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => *b as u8 as f64,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js_to_number(s),
        Some(_) => f64::NAN,
    }
}

/// `String(x)` of a JSON value (what `normalized()` does).
fn val_string(v: &Value) -> String {
    if let Some(t) = sentinel(v) {
        return t.to_string();
    }
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (_, Some(u)) => u.to_string(),
            _ => js_num(n.as_f64().unwrap_or(f64::NAN)),
        },
        other => other.to_string(),
    }
}

fn is_valid(c: &Value) -> bool {
    let Some(o) = c.as_object() else { return false };
    let ts = match o.get("timestamp") {
        Some(Value::String(s)) => parse_date(s),
        Some(other) => parse_date(&val_string(other)),
        None => f64::NAN,
    };
    if !ts.is_finite() {
        return false;
    }
    let n = |k: &str| val_number(o.get(k));
    let (op, hi, lo, cl, vol) = (n("openPrice"), n("highPrice"), n("lowPrice"), n("closePrice"), n("volume"));
    [op, hi, lo, cl, vol].iter().all(|x| x.is_finite()) && hi >= js_max(op, cl) && lo <= js_min(op, cl)
}

fn normalized(c: &Value) -> Candle {
    let o = c.as_object().unwrap();
    let s = |k: &str| o.get(k).map(val_string).unwrap_or_default();
    Candle {
        timestamp: s("timestamp"),
        openPrice: s("openPrice"),
        highPrice: s("highPrice"),
        lowPrice: s("lowPrice"),
        closePrice: s("closePrice"),
        volume: s("volume"),
        currency: o.get("currency").map(val_string),
    }
}

fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() { f64::NAN } else if a > b { a } else { b }
}
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() { f64::NAN } else if a < b { a } else { b }
}

fn parse_rows(bytes: &[u8]) -> Result<Vec<Candle>> {
    match serde_json::from_slice::<Vec<Candle>>(bytes) {
        Ok(v) => Ok(v),
        Err(_) => {
            // rows written by something else (numbers, extra fields): normalise like the writer would have
            let v: Vec<Value> = serde_json::from_slice(bytes)?;
            Ok(v.iter().filter(|c| c.is_object()).map(normalized).collect())
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// rollup data: { "15m": [[t,o,h,l,c,v,wh,wl],...], ... } (interval order is kept)

pub type Row = Vec<f64>;
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RollData(pub Vec<(String, Vec<Row>)>);

impl RollData {
    fn parse(bytes: &[u8]) -> Result<RollData> {
        let m: Map<String, Value> = serde_json::from_slice(bytes)?;
        let mut out = vec![];
        for (k, v) in m {
            let rows: Vec<Vec<Option<f64>>> = serde_json::from_value(v)?;
            out.push((k, rows.into_iter().map(|r| r.into_iter().map(|x| x.unwrap_or(f64::NAN)).collect()).collect()));
        }
        Ok(RollData(out))
    }
    fn get(&self, name: &str) -> &[Row] {
        self.0.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_slice()).unwrap_or(&[])
    }
    fn set(&mut self, name: &str, rows: Vec<Row>) {
        if let Some(e) = self.0.iter_mut().find(|(k, _)| k == name) {
            e.1 = rows;
        } else {
            self.0.push((name.to_string(), rows));
        }
    }
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push('{');
        for (i, (k, rows)) in self.0.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            push_json_str(&mut out, k);
            out.push(':');
            rows_to_json(&mut out, rows);
        }
        out.push('}');
        out
    }
    fn all_count(&self) -> usize {
        self.0.iter().map(|(_, v)| v.len()).sum()
    }
}

fn rows_to_json(out: &mut String, rows: &[Row]) {
    out.push('[');
    for (i, r) in rows.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('[');
        for (j, x) in r.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            push_json_num(out, *x);
        }
        out.push(']');
    }
    out.push(']');
}

fn at(r: &[f64], i: usize) -> f64 {
    r.get(i).copied().unwrap_or(f64::NAN)
}

/// f64 that prints like a JS integer when it is one.
fn num_value(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e15 {
        Value::from(f as i64)
    } else {
        serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
    }
}

fn wick_bounds(o: f64, h: f64, l: f64, c: f64) -> (f64, f64) {
    let top = js_max(o, c);
    let bottom = js_min(o, c);
    let limit = js_max((c - o).abs() * 4.0, js_max(o.abs(), c.abs()) * 0.005);
    (js_min(h, top + limit), js_max(l, bottom - limit))
}

/// Fold the rows of ONE bucket (JS foldBars on a single group).
fn fold_group(list: &[&Row], time: f64) -> Row {
    let mut sorted: Vec<&Row> = list.to_vec();
    sorted.sort_by(|a, b| at(a, 0).partial_cmp(&at(b, 0)).unwrap_or(std::cmp::Ordering::Equal));
    let mut x: Row = sorted[0].clone();
    x[0] = time;
    while x.len() < 8 {
        x.push(f64::NAN);
    }
    for r in &sorted[1..] {
        let g = |i| at(r, i);
        x[2] = js_max(x[2], g(2));
        x[3] = js_min(x[3], g(3));
        x[4] = g(4);
        x[5] += g(5);
        x[6] = js_max(x[6], g(6));
        x[7] = js_min(x[7], g(7));
    }
    x
}

/// Prefer a complete finer bucket over an existing coarse one; never double-count overlapping resolutions.
fn summary_rows(data: &RollData, seconds: f64) -> Vec<Row> {
    let mut merged: BTreeMap<i64, Row> = BTreeMap::new();
    for (name, step) in [("1h", 3600.0), ("30m", 1800.0), ("15m", 900.0)] {
        if step > seconds {
            continue;
        }
        // buckets in time order, each bucket's rows in time order (stable: equal times keep the stored order), as the
        // per-bucket map + fold_group's own sort gave
        let mut keyed: Vec<(i64, &Row)> = data.get(name).iter().map(|r| (((at(r, 0) / seconds).floor() * seconds) as i64, r)).collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0).then(at(a.1, 0).partial_cmp(&at(b.1, 0)).unwrap_or(std::cmp::Ordering::Equal)));
        let mut i = 0;
        while i < keyed.len() {
            let time = keyed[i].0;
            let mut j = i + 1;
            while j < keyed.len() && keyed[j].0 == time {
                j += 1;
            }
            let n = j - i;
            if step == seconds || n as f64 * step >= seconds || !merged.contains_key(&time) {
                let list: Vec<&Row> = keyed[i..j].iter().map(|x| x.1).collect();
                merged.insert(time, fold_group(&list, time as f64));
            }
            i = j;
        }
    }
    merged.into_values().collect()
}

fn is_kr(symbol: &str) -> bool {
    let b = symbol.as_bytes();
    (b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())) || symbol == "KOSPI" || symbol == "KOSDAQ"
}

/// Midnight (UTC seconds) of the market-local day containing `time`.
fn local_day(time: f64, symbol: &str) -> f64 {
    use jiff::{tz::TimeZone, Timestamp};
    static ZONES: OnceLock<(TimeZone, TimeZone)> = OnceLock::new();
    let (seoul, ny) = ZONES.get_or_init(|| (TimeZone::get("Asia/Seoul").unwrap_or(TimeZone::UTC), TimeZone::get("America/New_York").unwrap_or(TimeZone::UTC)));
    let tz = if is_kr(symbol) { seoul } else { ny };
    let Ok(ts) = Timestamp::from_millisecond((time * 1000.0).floor() as i64) else { return f64::NAN };
    match ts.to_zoned(tz.clone()).start_of_day() {
        Ok(z) => z.timestamp().as_second() as f64,
        Err(_) => f64::NAN,
    }
}

/// rollup-daily.cjs `isShortDay`: NYSE early closes (13:00 ET) by rule. 3 July when 4 July falls on Tue-Fri, the day after
/// Thanksgiving, 24 December on Mon-Thu (a Friday 24 December is the observed Christmas holiday).
fn is_short_day(date: &str) -> bool {
    let Some(md) = date.get(5..) else { return false };
    let thanksgiving = ("11-23"..="11-29").contains(&md);
    if md != "07-03" && md != "12-24" && !thanksgiving {
        return false;
    }
    let ms = parse_date(&format!("{}T00:00:00Z", date));
    if !ms.is_finite() {
        return false;
    }
    let dow = ((ms / 86_400_000.0).floor() as i64 + 4).rem_euclid(7);
    if thanksgiving {
        dow == 5
    } else {
        (1..=4).contains(&dow)
    }
}
/// rollup-daily.cjs `usSessionEnd`: regular-session end (ET minutes) for any date.
pub fn us_session_end(date: &str) -> i64 {
    if is_short_day(date) {
        780
    } else {
        960
    }
}
const KR_NXT_START: &str = "2025-03-04";

/// JS `zoneClock`: (YYYY-MM-DD, minute of day) of `time` in the market zone.
fn zone_clock(time: f64, seoul: bool) -> Option<(String, i64)> {
    use jiff::{tz::TimeZone, Timestamp};
    static ZONES: OnceLock<(TimeZone, TimeZone)> = OnceLock::new();
    let (s, ny) = ZONES.get_or_init(|| (TimeZone::get("Asia/Seoul").unwrap_or(TimeZone::UTC), TimeZone::get("America/New_York").unwrap_or(TimeZone::UTC)));
    let z = Timestamp::from_millisecond((time * 1000.0).floor() as i64).ok()?.to_zoned(if seoul { s.clone() } else { ny.clone() });
    Some((format!("{:04}-{:02}-{:02}", z.year(), z.month(), z.day()), z.hour() as i64 * 60 + z.minute() as i64))
}

fn is_crypto(symbol: &str) -> bool {
    let alnum = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase());
    symbol.strip_prefix("KRW-").is_some_and(alnum) || symbol.strip_suffix("USDT").is_some_and(alnum)
}

/// JS `sessionData`: the 15m/30m/1h rows of a rollup month that count toward a daily candle (history-store.cjs
/// `sessionRule`: US whole bars inside 09:30-16:00 ET / 13:00 early close; Korean whole bars inside 09:00-15:30 KST, plus
/// traded stock bars outside it from NXT's start; crypto keeps every row).
fn session_data(data: &RollData, symbol: &str) -> RollData {
    if is_crypto(symbol) {
        return RollData(data.0.clone());
    }
    let index = symbol == "KOSPI" || symbol == "KOSDAQ";
    let kr = is_kr(symbol);
    let keep = |r: &Row, step: f64| -> bool {
        let Some((date, minute)) = zone_clock(at(r, 0), kr) else { return false };
        let (open, end) = if kr { (540, 930) } else { (570, us_session_end(&date)) };
        if minute >= open && minute as f64 + step / 60.0 <= end as f64 {
            return true;
        }
        kr && !index && date.as_str() >= KR_NXT_START && at(r, 5) > 0.0
    };
    let mut out = RollData::default();
    for (name, step) in [("15m", 900.0), ("30m", 1800.0), ("1h", 3600.0)] {
        if data.0.iter().any(|(k, _)| k == name) {
            out.0.push((name.to_string(), data.get(name).iter().filter(|r| keep(r, step)).cloned().collect()));
        }
    }
    out
}

fn month_cut(now: f64, months: i64) -> String {
    let (y, m, _) = civil_from_days((now / 86_400_000.0).floor() as i64);
    let total = y * 12 + (m - 1) - months;
    format!("{:04}-{:02}", total.div_euclid(12), total.rem_euclid(12) + 1)
}

fn month_start_secs(month: &str) -> f64 {
    parse_date(&format!("{}-01T00:00:00Z", month)) / 1000.0
}

fn note_writer(info: &mut Value, writer: Option<&str>, interval: &str, bars: &[Row]) {
    let Some(writer) = writer else { return };
    if bars.is_empty() {
        return;
    }
    let Some(info) = info.as_object_mut() else { return };
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for b in bars {
        let t = at(b, 0);
        if t < lo {
            lo = t;
        }
        if t > hi {
            hi = t;
        }
    }
    let w = info.entry("writers").or_insert_with(|| json!({}));
    if !w.is_object() {
        *w = json!({});
    }
    let r = w.as_object_mut().unwrap().entry(writer.to_string()).or_insert_with(|| json!({}));
    if !r.is_object() {
        *r = json!({});
    }
    let r = r.as_object_mut().unwrap();
    let (s0, s1) = match r.get(interval).and_then(|v| v.as_array()) {
        Some(a) => (a.first().and_then(|x| x.as_f64()).unwrap_or(f64::INFINITY), a.get(1).and_then(|x| x.as_f64()).unwrap_or(f64::NEG_INFINITY)),
        None => (f64::INFINITY, f64::NEG_INFINITY),
    };
    r.insert(interval.to_string(), json!([num_value(lo.min(s0)), num_value(hi.max(s1))]));
}

/// 15m bucket spans [from,to) written by an external source; the 1-minute compression must not replace those buckets.
fn external_spans(info: Option<&Value>) -> Vec<(f64, f64)> {
    let mut out = vec![];
    if let Some(w) = info.and_then(|i| i.get("writers")).and_then(|w| w.as_object()) {
        for (writer, by) in w {
            if writer == "toss" {
                continue;
            }
            if let Some(a) = by.get("15m").and_then(|v| v.as_array()) {
                out.push((a.first().and_then(|x| x.as_f64()).unwrap_or(f64::NAN), a.get(1).and_then(|x| x.as_f64()).unwrap_or(f64::NAN) + 900.0));
            }
        }
    }
    out
}

/// A stored 30m/1h row is redundant when complete 15m bars or an Alpaca 15m span cover its whole bucket.
fn coarse_covered<'a>(data: &'a RollData, info: &'a Value) -> impl Fn(&Row, f64) -> bool + 'a {
    let quarters: HashSet<i64> = data.get("15m").iter().map(|r| at(r, 0) as i64).collect();
    let span: Option<(f64, f64)> = info.get("writers").and_then(|w| w.get("alpaca")).and_then(|a| a.get("15m")).and_then(|v| v.as_array()).and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)));
    move |r: &Row, step: f64| {
        let mut n = 0.0;
        let mut t = at(r, 0);
        while t < at(r, 0) + step {
            if quarters.contains(&(t as i64)) {
                n += 1.0;
            }
            t += 900.0;
        }
        n * 900.0 >= step || span.map_or(false, |(a, b)| a <= at(r, 0) && at(r, 0) + step - 900.0 <= b)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// names

/// `^(.+)--(<mid>)--(adjusted|original)$`
fn split_series<'a>(name: &'a str, mids: &[&'a str]) -> Option<(&'a str, &'a str, &'a str)> {
    let (rest, kind) = if let Some(r) = name.strip_suffix("--adjusted") {
        (r, "adjusted")
    } else if let Some(r) = name.strip_suffix("--original") {
        (r, "original")
    } else {
        return None;
    };
    for m in mids {
        if let Some(sym) = rest.strip_suffix(&format!("--{}", m)) {
            if !sym.is_empty() {
                return Some((sym, m, kind));
            }
        }
    }
    None
}
fn sym_chars(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase() || c == b'.' || c == b'-')
}
fn series_dir(name: &str) -> bool {
    split_series(name, &["1m", "1d", "rollup"]).map_or(false, |(s, _, _)| sym_chars(s))
}

/// `^\d{4}-\d{2}-[a-f0-9-]+\.json\.gz$`
fn chunk_file_ok(s: &str) -> bool {
    let Some(tail) = s.strip_suffix(".json.gz") else { return false };
    let t = tail.as_bytes();
    t.len() >= 9 && t[..4].iter().all(u8::is_ascii_digit) && t[4] == b'-' && t[5..7].iter().all(u8::is_ascii_digit) && t[7] == b'-' && t[8..].iter().all(|c| matches!(c, b'a'..=b'f' | b'0'..=b'9' | b'-'))
}

/// Months of one merge from which on they are written as one pack.
const PACK_MIN: usize = 6;
fn pack_file(id: &str) -> String {
    format!("pack-{id}.bin")
}
/// `pack-<12 hex digits>.bin`
pub fn is_pack(name: &str) -> bool {
    name.strip_prefix("pack-").and_then(|n| n.strip_suffix(".bin")).is_some_and(pack_id_ok)
}
fn pack_id_ok(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|c| matches!(c, b'a'..=b'f' | b'0'..=b'9'))
}
/// The file on the disk that holds a month: its own, or its pack.
fn stored_in(info: &Value) -> Option<String> {
    match info.get("pack").and_then(|p| p.as_str()) {
        Some(id) => Some(pack_file(id)),
        None => info.get("file").and_then(|f| f.as_str()).map(String::from),
    }
}
/// The gzip bytes of a month.
fn month_bytes(dir: &Path, info: &Value) -> Result<Vec<u8>> {
    let name = stored_in(info).ok_or_else(|| anyhow!("chunk without file"))?;
    if info.get("pack").is_none() {
        return Ok(fs::read(dir.join(name))?);
    }
    let (at, len) = (info.get("at").and_then(|v| v.as_u64()), info.get("bytes").and_then(|v| v.as_u64()));
    let (Some(at), Some(len)) = (at, len.filter(|l| *l <= MAX_CHUNK as u64)) else { bail!("invalid index") };
    let mut f = fs::File::open(dir.join(name))?;
    f.seek(SeekFrom::Start(at))?;
    let mut out = vec![0u8; len as usize];
    f.read_exact(&mut out)?;
    Ok(out)
}
/// The month files and packs that index `old` names and `new` does not, for an import that replaces the index: nothing reads them any more.
pub fn replaced_files(old: &[u8], new: &[u8]) -> Vec<String> {
    let names = |b: &[u8]| -> Option<HashSet<String>> { Some(serde_json::from_slice::<Value>(b).ok()?.get("months")?.as_object()?.values().filter_map(stored_in).collect()) };
    let (Some(old), Some(new)) = (names(old), names(new)) else { return vec![] };
    let mut gone: Vec<String> = old.into_iter().filter(|n| !new.contains(n) && (chunk_file_ok(n) || is_pack(n))).collect();
    gone.sort();
    gone
}
/// How many months of a series folder are stored in packs.
pub fn packed_months(dir: &Path) -> u64 {
    let idx: Option<Value> = fs::read(dir.join("index.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
    idx.as_ref().and_then(|i| i.get("months")).and_then(|m| m.as_object()).map_or(0, |m| m.values().filter(|c| c.get("pack").is_some()).count() as u64)
}
/// A series folder with packs as other editions read it: index.json without packs and the packed months as files.
/// None: nothing is packed there, the folder is that format already. A month whose pack cannot be read is left out, as the store itself
/// counts it as absent.
pub fn unpacked(dir: &Path) -> Result<Option<(String, Vec<(String, Vec<u8>)>)>> {
    let run = |last: bool| -> Result<Option<(String, Vec<(String, Vec<u8>)>)>> {
        let mut idx: Value = serde_json::from_slice(&fs::read(dir.join("index.json"))?)?;
        let (mut out, mut lost) = (vec![], vec![]);
        for (month, info) in idx.get_mut("months").and_then(|m| m.as_object_mut()).into_iter().flat_map(|m| m.iter_mut()) {
            if info.get("pack").is_none() {
                continue;
            }
            let bytes = match month_bytes(dir, info) {
                Ok(b) => b,
                Err(_) if last => {
                    lost.push(month.clone());
                    continue;
                }
                Err(e) => return Err(e),
            };
            let o = info.as_object_mut().ok_or_else(|| anyhow!("invalid index"))?;
            o.shift_remove("pack");
            o.shift_remove("at");
            out.push((o.get("file").and_then(|f| f.as_str()).filter(|f| chunk_file_ok(f)).ok_or_else(|| anyhow!("invalid index"))?.to_string(), bytes));
        }
        for m in &lost {
            idx["months"].as_object_mut().unwrap().shift_remove(m);
        }
        Ok((!out.is_empty() || !lost.is_empty()).then(|| (jstr(&idx), out)))
    };
    // a pack replaced between the two reads: the new index names the new one
    run(false).or_else(|_| run(true))
}

pub fn key_for(symbol: &str, interval: &str, adjusted: bool) -> Result<String> {
    let code = symbol.to_uppercase();
    if !sym_chars(&code) || code.len() > 20 || !["1m", "1d"].contains(&interval) {
        bail!(E_CHECK);
    }
    Ok(format!("{}--{}--{}", code, interval, if adjusted { "adjusted" } else { "original" }))
}

pub fn roll_key(symbol: &str, adjusted: bool) -> String {
    format!("{}--rollup--{}", symbol.to_uppercase(), if adjusted { "adjusted" } else { "original" })
}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>().map_or(false, |i| i.kind() == std::io::ErrorKind::NotFound)
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::with_capacity(bytes.len() / 4 + 64), flate2::Compression::new(1));
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

fn gunzip(bytes: &[u8], limit: Option<usize>) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len() * 6);
    let d = flate2::read::GzDecoder::new(bytes);
    match limit {
        Some(l) => {
            d.take(l as u64 + 1).read_to_end(&mut out)?;
            if out.len() > l {
                bail!("Cannot create a Buffer larger than {} bytes", l);
            }
        }
        None => {
            let mut d = d;
            d.read_to_end(&mut out)?;
        }
    }
    Ok(out)
}

fn durable(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

/// Flushes files that were written without it. Same safety as `durable` for each (all are on the disk before the index names them), but
/// macOS then updates its own file tables once instead of once per file: a quarter of the counted writes (tools/mac-write-bench.py).
fn flush_all(files: &[PathBuf]) -> Result<()> {
    for f in files {
        fs::OpenOptions::new().write(true).open(f)?.sync_all()?;
    }
    Ok(())
}

fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

fn jstr(v: &Value) -> String {
    serde_json::to_string(v).unwrap()
}

fn vnum(v: Option<&Value>) -> f64 {
    v.and_then(|x| x.as_f64()).unwrap_or(f64::NAN)
}

struct Lru<T> {
    items: Vec<(String, T)>,
}
impl<T: Clone> Lru<T> {
    fn new() -> Self {
        Lru { items: vec![] }
    }
    fn get(&mut self, k: &str) -> Option<T> {
        let i = self.items.iter().position(|(x, _)| x == k)?;
        let it = self.items.remove(i);
        let v = it.1.clone();
        self.items.push(it);
        Some(v)
    }
    fn put(&mut self, k: String, v: T) {
        self.items.retain(|(x, _)| *x != k);
        self.items.push((k, v));
        while self.items.len() > 24 {
            self.items.remove(0);
        }
    }
    fn delete(&mut self, k: &str) {
        self.items.retain(|(x, _)| x != k);
    }
    fn delete_prefix(&mut self, p: &str) {
        self.items.retain(|(x, _)| !x.starts_with(p));
    }
    fn clear(&mut self) {
        self.items.clear();
    }
}

/// `index.json` per series. The JS store keeps every index it has read (a `Map`); a JS object is compact, a
/// `serde_json::Value` is not: a 16,700-series store (171 MB of index files) held ~2 GB as `Value`s. The cache is only
/// a memo of what is on disk (every write commits the file before it is cached), so it is kept in two tiers:
/// - hot: parsed `Value`s, bounded by the JSON size they came from (`HOT_BYTES`, about 10x that in memory);
/// - cold: the JSON text of up to `ENTRY_CAP` series, parsed again (to the same value: preserve_order +
///   float_roundtrip) and moved to the hot tier when asked for.
/// Least recently used entries beyond either bound are dropped and read from disk again when needed.
const ENTRY_CAP: usize = 2048;
const HOT_BYTES: usize = 4 << 20;
struct Entries {
    hot: HashMap<String, (Arc<Value>, u64, usize)>,
    hot_bytes: usize,
    cold: HashMap<String, (Arc<str>, u64)>,
    tick: u64,
}
impl Entries {
    fn new() -> Self {
        Entries { hot: HashMap::new(), hot_bytes: 0, cold: HashMap::new(), tick: 0 }
    }
    fn get(&mut self, k: &str) -> Option<Arc<Value>> {
        self.tick += 1;
        let t = self.tick;
        if let Some(e) = self.hot.get_mut(k) {
            e.1 = t;
            return Some(e.0.clone());
        }
        let text = {
            let e = self.cold.get_mut(k)?;
            e.1 = t;
            e.0.clone()
        };
        let v: Value = serde_json::from_str(&text).ok()?;
        let v = Arc::new(v);
        self.put_hot(k.to_string(), v.clone(), text.len());
        Some(v)
    }
    fn insert(&mut self, k: String, v: Arc<Value>) {
        let text: Arc<str> = jstr(&v).into();
        self.tick += 1;
        let n = text.len();
        self.cold.insert(k.clone(), (text, self.tick));
        if self.cold.len() > ENTRY_CAP + ENTRY_CAP / 4 {
            // drop the oldest quarter in one pass
            let mut ticks: Vec<u64> = self.cold.values().map(|e| e.1).collect();
            ticks.sort_unstable();
            let cut = ticks[self.cold.len() - ENTRY_CAP];
            self.cold.retain(|_, e| e.1 >= cut);
        }
        self.put_hot(k, v, n);
    }
    fn put_hot(&mut self, k: String, v: Arc<Value>, n: usize) {
        self.tick += 1;
        if let Some(old) = self.hot.insert(k, (v, self.tick, n)) {
            self.hot_bytes -= old.2;
        }
        self.hot_bytes += n;
        if self.hot_bytes > HOT_BYTES && self.hot.len() > 1 {
            // keep the newest entries that fit in three quarters of the bound (the newest one always stays)
            let mut by_age: Vec<(u64, usize)> = self.hot.values().map(|e| (e.1, e.2)).collect();
            by_age.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            let (mut sum, mut cut) = (0usize, 0u64);
            for (i, (t, n)) in by_age.iter().enumerate() {
                if i > 0 && sum + n > HOT_BYTES * 3 / 4 {
                    cut = *t + 1;
                    break;
                }
                sum += n;
            }
            if cut > 0 {
                self.hot.retain(|_, e| e.1 >= cut);
                self.hot_bytes = self.hot.values().map(|e| e.2).sum();
            }
        }
    }
    fn remove(&mut self, k: &str) {
        if let Some(old) = self.hot.remove(k) {
            self.hot_bytes -= old.2;
        }
        self.cold.remove(k);
    }
    fn clear(&mut self) {
        self.hot.clear();
        self.hot_bytes = 0;
        self.cold.clear();
    }
}

struct Cache {
    entries: Entries,
    chunks: Lru<Arc<Vec<Candle>>>,
    rolls: Lru<Arc<RollData>>,
}

// ---------------------------------------------------------------------------------------------------------------

pub struct ReadReq {
    pub symbol: String,
    pub interval: String,
    pub adjusted: bool,
    /// `Date.parse(before)` (ms) or +infinity
    pub before: f64,
    /// `Number(limit)`; NaN/0 mean the default 24000
    pub limit: f64,
}

pub struct ReadOut {
    parts: Vec<(Arc<Vec<Candle>>, Option<Vec<usize>>)>,
    skip: usize,
    pub last_fetched_at: Value,
    pub revision: Value,
}

impl ReadOut {
    pub fn count(&self) -> usize {
        self.parts.iter().map(|(c, i)| i.as_ref().map_or(c.len(), |i| i.len())).sum::<usize>() - self.skip
    }
    fn each(&self, mut f: impl FnMut(&Candle)) {
        let mut skip = self.skip;
        for (rows, idx) in self.parts.iter() {
            let n = idx.as_ref().map_or(rows.len(), |i| i.len());
            if skip >= n {
                skip -= n;
                continue;
            }
            for k in skip..n {
                f(&rows[idx.as_ref().map_or(k, |i| i[k])]);
            }
            skip = 0;
        }
    }
    /// `{"candles":[...],"lastFetchedAt":..,"revision":..,"source":"disk"}`
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(self.count() * 140 + 80);
        out.push_str("{\"candles\":[");
        let mut first = true;
        self.each(|c| {
            if !first {
                out.push(',');
            }
            first = false;
            c.push_json(&mut out);
        });
        out.push_str("],\"lastFetchedAt\":");
        out.push_str(&jstr(&self.last_fetched_at));
        out.push_str(",\"revision\":");
        out.push_str(&jstr(&self.revision));
        out.push_str(",\"source\":\"disk\"}");
        out
    }
    /// Same data as a serde Value (for napi's direct object conversion; measured slower than the JSON text).
    pub fn to_value(&self) -> Value {
        let mut list = Vec::with_capacity(self.count());
        self.each(|c| list.push(serde_json::to_value(c).unwrap()));
        json!({"candles": list, "lastFetchedAt": self.last_fetched_at, "revision": self.revision, "source": "disk"})
    }
    /// Column form: one array per field (for the boundary-cost experiment).
    pub fn columns(&self) -> [Vec<String>; 7] {
        let mut cols: [Vec<String>; 7] = Default::default();
        self.each(|c| {
            cols[0].push(c.timestamp.clone());
            cols[1].push(c.openPrice.clone());
            cols[2].push(c.highPrice.clone());
            cols[3].push(c.lowPrice.clone());
            cols[4].push(c.closePrice.clone());
            cols[5].push(c.volume.clone());
            cols[6].push(c.currency.clone().unwrap_or_default());
        });
        cols
    }
}

pub struct MergeReq {
    pub symbol: String,
    pub interval: String,
    /// adjusted for the key (`adjusted=true` default: only a defined falsy value selects originals)
    pub key_adjusted: bool,
    /// `req.adjusted!==false`
    pub adjust_check: bool,
    pub skip_adjust_check: bool,
}

/// history-store.cjs `splitRatio`: a split seen through rounded prices. Shared rows of the last 45 stored days that moved by
/// 8 % or more: at least 3 and 80 % of all shared rows, opens and closes on one ratio within what rounding explains.
fn decimals_of(v: f64) -> i32 {
    let (v, mut p) = (v.abs(), 1.0);
    for d in 0..6 {
        let x = v * p;
        if (x - (x + 0.5).floor()).abs() < 1e-6 {
            return d;
        }
        p *= 10.0;
    }
    6
}
fn split_ratio<'a>(pairs: impl Iterator<Item = (&'a Candle, &'a Candle)>, cutoff: f64, newest: f64) -> bool {
    let (mut rows, mut shared, mut new_dec, mut old_dec) = (vec![], 0usize, 0, 0);
    for (c, old) in pairs {
        let t = c.ms();
        if t >= cutoff || t < newest - 45.0 * 86_400_000.0 {
            continue;
        }
        let (nc, no) = (js_to_number(&c.closePrice), js_to_number(&c.openPrice));
        let (oc, oo) = (js_to_number(&old.closePrice), js_to_number(&old.openPrice));
        if !(nc > 0.0 && no > 0.0 && oc > 0.0 && oo > 0.0) {
            continue;
        }
        shared += 1;
        new_dec = new_dec.max(decimals_of(nc)).max(decimals_of(no));
        old_dec = old_dec.max(decimals_of(oc)).max(decimals_of(oo));
        if (nc / oc - 1.0).abs() >= 0.08 {
            rows.push([(nc, oc), (no, oo)]);
        }
    }
    if rows.len() < 3 || (rows.len() as f64) < shared as f64 * 0.8 {
        return false;
    }
    let (nu, ou) = (10f64.powi(-new_dec), 10f64.powi(-old_dec));
    let (mut lo, mut hi, mut tol) = (f64::INFINITY, 0.0f64, 0.0f64);
    for (a, b) in rows.into_iter().flatten() {
        let r = a / b;
        lo = lo.min(r);
        hi = hi.max(r);
        tol = tol.max(nu / a + ou / b);
    }
    hi / lo - 1.0 <= tol.max(0.0005).min(0.01)
}

/// Where notes about skipped months and failed series go (the host sets its log; default: stderr).
static NOTE_SINK: OnceLock<fn(&str)> = OnceLock::new();
pub fn set_note_sink(f: fn(&str)) {
    let _ = NOTE_SINK.set(f);
}

pub struct HistoryStore {
    pub dir: PathBuf,
    /// New daily months are packed. Off by default (the Electron edition's JS store cannot read packs), the desktop app turns it on.
    pub packs: bool,
    noted: Mutex<HashSet<String>>,
    cache: Mutex<Cache>,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl HistoryStore {
    pub fn new(dir: &str) -> HistoryStore {
        let p = PathBuf::from(dir);
        let abs = if p.is_absolute() { p } else { std::env::current_dir().unwrap_or_default().join(p) };
        // path.resolve: normalise `.`/`..` and trailing separators
        let mut norm = PathBuf::new();
        for c in abs.components() {
            match c {
                std::path::Component::ParentDir => {
                    norm.pop();
                }
                std::path::Component::CurDir => {}
                other => norm.push(other),
            }
        }
        HistoryStore { dir: norm, packs: false, noted: Mutex::new(HashSet::new()), cache: Mutex::new(Cache { entries: Entries::new(), chunks: Lru::new(), rolls: Lru::new() }), locks: Mutex::new(HashMap::new()) }
    }

    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.locks.lock().unwrap().entry(key.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    }
    fn in_queue<T>(&self, key: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let m = self.lock_for(key);
        let _g = m.lock().unwrap_or_else(|e| e.into_inner());
        f()
    }
    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Another process may compact a series and delete chunks our cached index still names: forget and retry once on ENOENT.
    /// `keys`: every series whose cached index the work uses (a rollup build reads the minute series too).
    fn reloading<T>(&self, keys: &[&str], mut run: impl FnMut() -> Result<T>) -> Result<T> {
        match run() {
            Err(e) if is_not_found(&e) => {
                for key in keys {
                    self.forget(key);
                }
                run()
            }
            other => other,
        }
    }

    /// Logs a text once.
    pub fn note(&self, text: &str) {
        let mut n = self.noted.lock().unwrap_or_else(|e| e.into_inner());
        if n.len() >= 1000 {
            n.clear();
        }
        if n.insert(text.to_string()) {
            match NOTE_SINK.get() {
                Some(f) => f(&format!("[history-store] {}", text)),
                None => eprintln!("[history-store] {}", text),
            }
        }
    }
    /// A month file that is gone although the index on disk still names it (two apps committing over each other, a damaged
    /// disk) counts as an absent month: Ok(None), noted once, skipped by reads, and left out of the index by the next write
    /// or compaction. When the index on disk names another file, another process replaced it: the error goes to `reloading`.
    fn or_gone<T>(&self, key: &str, month: &str, info: &Value, loaded: Result<T>) -> Result<Option<T>> {
        let e = match loaded {
            Ok(v) => return Ok(Some(v)),
            Err(e) => e,
        };
        let file = info.get("file").and_then(|f| f.as_str()).unwrap_or("");
        let indexed = || -> Option<String> {
            let idx: Value = serde_json::from_str(&fs::read_to_string(self.dir.join(key).join("index.json")).ok()?).ok()?;
            idx.get("months")?.get(month)?.get("file")?.as_str().map(String::from)
        };
        if !is_not_found(&e) || indexed().as_deref() != Some(file) {
            return Err(e);
        }
        self.note(&format!("{} {}: {} is missing, month skipped", key, month, file));
        Ok(None)
    }
    fn month_rows(&self, key: &str, month: &str, info: &Value) -> Result<Option<Arc<Vec<Candle>>>> {
        self.or_gone(key, month, info, self.chunk(key, info))
    }
    pub fn roll_month(&self, key: &str, month: &str, info: &Value) -> Result<Option<Arc<RollData>>> {
        self.or_gone(key, month, info, self.roll_data(key, info))
    }

    pub fn forget(&self, key: &str) {
        let mut c = self.cache();
        c.entries.remove(key);
        let p = format!("{}/", key);
        c.chunks.delete_prefix(&p);
        c.rolls.delete_prefix(&p);
    }

    /// The files on the disk were replaced (an import): nothing read before counts any more.
    pub fn forget_all(&self) {
        let mut c = self.cache();
        c.entries.clear();
        c.chunks.clear();
        c.rolls.clear();
    }

    // ---- manifest -------------------------------------------------------------------------------------------

    pub fn manifest(&self, key: &str) -> Result<Arc<Value>> {
        if let Some(e) = self.cache().entries.get(key) {
            return Ok(e);
        }
        let load = self.lock_for(&format!("\0load:{}", key));
        let _g = load.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = self.cache().entries.get(key) {
            return Ok(e);
        }
        let e = Arc::new(self.load_manifest(key)?);
        self.cache().entries.insert(key.to_string(), e.clone());
        Ok(e)
    }

    fn load_manifest(&self, key: &str) -> Result<Value> {
        match fs::read_to_string(self.dir.join(key).join("index.json")) {
            Ok(text) => {
                let e: Value = serde_json::from_str(&text)?;
                let ok = vnum(e.get("version")) == 2.0
                    && e.get("months").and_then(|m| m.as_object()).map_or(false, |m| m.values().all(|c| c.get("file").and_then(|f| f.as_str()).map_or(false, chunk_file_ok) && c.get("pack").map_or(true, |p| p.as_str().is_some_and(pack_id_ok))));
                if !ok {
                    bail!("invalid index");
                }
                Ok(e)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut e = json!({"version": 2, "revision": 0, "lastFetchedAt": 0, "months": {}});
                let legacy = match fs::read(self.dir.join(format!("{}.json.gz", key))) {
                    Ok(bytes) => match gunzip(&bytes, Some(MAX_CHUNK)) {
                        Ok(raw) => serde_json::from_slice::<Value>(&raw).ok(),
                        Err(x) if x.downcast_ref::<std::io::Error>().is_some() => None, // Z_DATA_ERROR
                        Err(x) => return Err(x),
                    },
                    Err(x) if x.kind() == std::io::ErrorKind::NotFound => None,
                    Err(x) => return Err(x.into()),
                };
                if let Some(legacy) = legacy.filter(|l| vnum(l.get("version")) == 1.0) {
                    let mut groups: Vec<(String, Vec<Candle>)> = vec![];
                    for c in legacy.get("candles").and_then(|c| c.as_array()).map(|a| a.as_slice()).unwrap_or(&[]) {
                        if is_valid(c) {
                            let n = normalized(c);
                            let m = month_of_ms(n.ms());
                            match groups.iter_mut().find(|(k, _)| *k == m) {
                                Some(g) => g.1.push(n),
                                None => groups.push((m, vec![n])),
                            }
                        }
                    }
                    let lf = val_number(legacy.get("lastFetchedAt"));
                    e["lastFetchedAt"] = num_value(if lf.is_finite() { lf } else { 0.0 });
                    fs::create_dir_all(self.dir.join(key))?;
                    for (month, mut rows) in groups {
                        rows.sort_by(|a, b| a.ms().partial_cmp(&b.ms()).unwrap_or(std::cmp::Ordering::Equal));
                        let info = self.write_chunk(key, &month, &rows)?;
                        e["months"].as_object_mut().unwrap().insert(month, info);
                    }
                    self.commit(key, &e)?;
                }
                Ok(e)
            }
            Err(err) => Err(err.into()),
        }
    }

    pub fn commit(&self, key: &str, e: &Value) -> Result<()> {
        let dir = self.dir.join(key);
        fs::create_dir_all(&dir)?;
        let file = dir.join("index.json");
        let tmp = dir.join(format!("index.json.{}.tmp", std::process::id()));
        durable(&tmp, jstr(e).as_bytes())?;
        fs::rename(&tmp, &file)?;
        self.cache().entries.insert(key.to_string(), Arc::new(e.clone()));
        Ok(())
    }

    pub fn write_chunk(&self, key: &str, month: &str, rows: &[Candle]) -> Result<Value> {
        let info = self.write_chunk_unflushed(key, month, rows)?;
        flush_all(&[self.dir.join(key).join(info["file"].as_str().unwrap_or(""))])?;
        Ok(info)
    }
    /// The caller flushes the file (`flush_all`) before the index is written.
    fn write_chunk_unflushed(&self, key: &str, month: &str, rows: &[Candle]) -> Result<Value> {
        let file = format!("{}-{}.json.gz", month, uuid::Uuid::new_v4());
        let bytes = gzip(rows_json(rows).as_bytes());
        fs::write(self.dir.join(key).join(&file), &bytes)?;
        Ok(json!({"file": file, "bytes": bytes.len(), "count": rows.len(), "first": num_value(rows[0].ms()), "last": num_value(rows[rows.len() - 1].ms())}))
    }

    /// All months in one new file, on the disk when this returns.
    fn write_pack(&self, key: &str, months: &[(String, Vec<Candle>)]) -> Result<Vec<Value>> {
        let id = uuid::Uuid::new_v4().simple().to_string()[20..].to_string();
        let (mut all, mut infos) = (vec![], vec![]);
        for (month, rows) in months {
            let bytes = gzip(rows_json(rows).as_bytes());
            infos.push(json!({"file": format!("{month}-{id}.json.gz"), "bytes": bytes.len(), "count": rows.len(), "first": num_value(rows[0].ms()), "last": num_value(rows[rows.len() - 1].ms()), "pack": id, "at": all.len()}));
            all.extend(bytes);
        }
        durable(&self.dir.join(key).join(pack_file(&id)), &all)?;
        Ok(infos)
    }
    /// After `next` is the index on the disk: removes the files of `old` months that no month of `next` is stored in.
    fn drop_replaced<'a>(&self, key: &str, old: impl Iterator<Item = &'a Value>, next: &Value) {
        let keep: HashSet<String> = next["months"].as_object().into_iter().flat_map(|m| m.values()).filter_map(stored_in).collect();
        let mut gone = HashSet::new();
        for info in old {
            let Some(name) = stored_in(info).filter(|n| !keep.contains(n)) else { continue };
            self.cache().chunks.delete(&format!("{}/{}", key, info["file"].as_str().unwrap_or("")));
            if gone.insert(name.clone()) {
                let _ = fs::remove_file(self.dir.join(key).join(name));
            }
        }
    }

    pub fn chunk(&self, key: &str, info: &Value) -> Result<Arc<Vec<Candle>>> {
        let file = info.get("file").and_then(|f| f.as_str()).ok_or_else(|| anyhow!("chunk without file"))?;
        let id = format!("{}/{}", key, file);
        if let Some(c) = self.cache().chunks.get(&id) {
            return Ok(c);
        }
        let rows = Arc::new(parse_rows(&gunzip(&month_bytes(&self.dir.join(key), info)?, Some(MAX_CHUNK))?)?);
        self.cache().chunks.put(id, rows.clone());
        Ok(rows)
    }

    /// Several chunks at once (a daily series is hundreds of files; reading them one after the other took seconds in JS).
    /// None = a month whose file is gone (`or_gone`).
    fn chunks_parallel(&self, key: &str, infos: &[(&str, &Value)]) -> Result<Vec<Option<Arc<Vec<Candle>>>>> {
        if infos.len() <= 1 {
            return infos.iter().map(|(m, i)| self.month_rows(key, m, i)).collect();
        }
        let results: Vec<Result<Option<Arc<Vec<Candle>>>>> = std::thread::scope(|s| {
            let hs: Vec<_> = infos.iter().map(|(m, i)| s.spawn(move || self.month_rows(key, m, i))).collect();
            hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("chunk reader panicked")))).collect()
        });
        results.into_iter().collect()
    }

    // ---- read -----------------------------------------------------------------------------------------------

    pub fn read(&self, req: &ReadReq) -> Result<ReadOut> {
        let key = key_for(&req.symbol, &req.interval, req.adjusted)?;
        self.in_queue(&key, || self.reloading(&[&key], || self.read_current_key(&key, req)))
    }

    pub fn read_current(&self, req: &ReadReq) -> Result<ReadOut> {
        let key = key_for(&req.symbol, &req.interval, req.adjusted)?;
        self.read_current_key(&key, req)
    }

    fn read_current_key(&self, key: &str, req: &ReadReq) -> Result<ReadOut> {
        let entry = self.manifest(key)?;
        let limit = if req.limit.is_nan() || req.limit == 0.0 { 24000.0 } else { req.limit };
        let limit = limit.max(1.0).min(50000.0) as usize;
        let empty = Map::new();
        let months_map = entry.get("months").and_then(|m| m.as_object()).unwrap_or(&empty);
        let mut months: Vec<&String> = months_map.keys().collect();
        months.sort();
        months.reverse();
        let months: Vec<&String> = months.into_iter().filter(|m| !(vnum(months_map[*m].get("first")) >= req.before)).collect();
        let mut parts = vec![];
        let mut n = 0usize;
        let mut i = 0;
        // month chunks are read 16 at a time, newest first, until the limit is met
        while i < months.len() && n < limit {
            let batch: Vec<(&str, &Value)> = months[i..(i + 16).min(months.len())].iter().map(|m| (m.as_str(), &months_map[*m])).collect();
            for rows in self.chunks_parallel(key, &batch)? {
                if n >= limit {
                    break;
                }
                let Some(rows) = rows else { continue };
                if req.before.is_infinite() && req.before > 0.0 {
                    // every stored row has a finite timestamp
                    n += rows.len();
                    parts.push((rows, None));
                } else {
                    let idx: Vec<usize> = (0..rows.len()).filter(|k| rows[*k].ms() < req.before).collect();
                    n += idx.len();
                    parts.push((rows, Some(idx)));
                }
            }
            i += 16;
        }
        parts.reverse();
        let total: usize = parts.iter().map(|(c, i)| i.as_ref().map_or(c.len(), |i| i.len())).sum();
        Ok(ReadOut { parts, skip: total.saturating_sub(limit), last_fetched_at: entry.get("lastFetchedAt").cloned().unwrap_or(Value::Null), revision: entry.get("revision").cloned().unwrap_or(Value::Null) })
    }

    // ---- merge ----------------------------------------------------------------------------------------------

    /// Returns `{reset, revision, invalidCandles, newIssues, months}`; `months` (extra) lists the 1m months that changed so
    /// the caller can schedule a rollup.
    pub fn merge(&self, req: &MergeReq, candles: &[Value]) -> Result<Value> {
        let key = key_for(&req.symbol, &req.interval, req.key_adjusted)?;
        self.in_queue(&key, || self.reloading(&[&key], || self.merge_now(&key, req, candles)))
    }

    fn merge_now(&self, key: &str, req: &MergeReq, data: &[Value]) -> Result<Value> {
        let current = self.manifest(key)?;
        let (mut incoming, mut invalid) = (vec![], vec![]);
        for c in data {
            if is_valid(c) {
                incoming.push(normalized(c));
            } else {
                invalid.push(c);
            }
        }
        let mut new_issues = 0usize;
        let mut e: Value = (*current).clone();
        let mut groups: Vec<(String, Vec<Candle>)> = vec![];
        for c in incoming {
            let m = month_of_ms(c.ms());
            match groups.iter_mut().find(|(k, _)| *k == m) {
                Some(g) => g.1.push(c),
                None => groups.push((m, vec![c])),
            }
        }
        let mut reset = false;
        let mut old_by_ms: HashMap<i64, (usize, usize)> = HashMap::new();
        let mut old_chunks: Vec<Arc<Vec<Candle>>> = vec![];
        for (month, _) in &groups {
            if let Some(info) = e["months"].get(month) {
                let Some(rows) = self.month_rows(key, month, info)? else { continue };
                let ci = old_chunks.len();
                for (ri, c) in rows.iter().enumerate() {
                    old_by_ms.insert(c.ms() as i64, (ci, ri));
                }
                old_chunks.push(rows);
            }
        }
        // A whole-history price ratio of 2% or more means a split: stored rows are on the old scale and are refetched. Smaller
        // differences are dividend adjustment (Alpaca adjusts for dividends, Toss does not) and used to wipe whole histories.
        // Rounded split-adjusted prices: split_ratio.
        if req.adjust_check && !req.skip_adjust_check {
            let cutoff = now_ms() - if req.interval == "1d" { 7.0 * 86_400_000.0 } else { 1_800_000.0 };
            let (mut ratios, mut moved) = (vec![], 0usize);
            for (_, list) in &groups {
                for c in list {
                    let t = c.ms();
                    let Some(&(ci, ri)) = old_by_ms.get(&(t as i64)) else { continue };
                    let old = &old_chunks[ci][ri];
                    if t >= cutoff || js_to_number(&old.closePrice) <= 0.0 {
                        continue;
                    }
                    let ratio = js_to_number(&c.closePrice) / js_to_number(&old.closePrice);
                    if (ratio - 1.0).abs() >= 0.02 {
                        moved += 1;
                    }
                    if (ratio - 1.0).abs() >= 0.02 && (js_to_number(&c.openPrice) / js_to_number(&old.openPrice) - ratio).abs() < 0.000005 {
                        ratios.push(ratio);
                    }
                }
            }
            let newest = e["months"].as_object().map_or(0.0, |m| m.values().filter_map(|i| i.get("last")?.as_f64()).fold(0.0, f64::max));
            let exact = ratios.len() >= 3 && ratios.len() as f64 >= moved as f64 * 0.8 && ratios.iter().cloned().fold(f64::NEG_INFINITY, f64::max) - ratios.iter().cloned().fold(f64::INFINITY, f64::min) < 0.000005;
            let pairs = groups.iter().flat_map(|(_, l)| l.iter()).filter_map(|c| old_by_ms.get(&(c.ms() as i64)).map(|&(ci, ri)| (c, &old_chunks[ci][ri])));
            if exact || split_ratio(pairs, cutoff, newest) {
                e["months"] = json!({});
                let r = vnum(e.get("revision"));
                e["revision"] = num_value(r + 1.0);
                reset = true;
            }
        }
        fs::create_dir_all(self.dir.join(key))?;
        if !invalid.is_empty() {
            if !e.get("issues").map_or(false, |i| i.is_object()) {
                e.as_object_mut().unwrap().insert("issues".into(), json!({}));
            }
            let bytes = serde_json::to_string(&invalid.iter().map(|c| desentinel(c)).collect::<Vec<_>>())?.into_bytes();
            use sha2::{Digest, Sha256};
            let hash: String = Sha256::digest(&bytes).iter().map(|b| format!("{:02x}", b)).collect();
            if e["issues"].get(&hash).is_none() {
                let file = format!("issues-{}.json.gz", hash);
                let compressed = gzip(&bytes);
                durable(&self.dir.join(key).join(&file), &compressed)?;
                e["issues"].as_object_mut().unwrap().insert(hash, json!({"file": file, "bytes": compressed.len(), "count": invalid.len()}));
                new_issues = invalid.len();
            }
        }
        let touched: Vec<String> = groups.iter().map(|(m, _)| m.clone()).collect();
        let mut fresh: Vec<(String, Vec<Candle>)> = vec![];
        for (month, list) in groups {
            let mut rows: BTreeMap<i64, Candle> = BTreeMap::new();
            let mut stored = None;
            if !reset {
                if let Some(info) = e["months"].get(&month) {
                    stored = self.month_rows(key, &month, info)?;
                    for c in stored.iter().flat_map(|r| r.iter()) {
                        rows.insert(c.ms() as i64, c.clone());
                    }
                }
            }
            for c in list {
                rows.insert(c.ms() as i64, c);
            }
            let sorted: Vec<Candle> = rows.into_values().collect();
            // The same candles again (pages overlap, the last days are asked for on every pass): the stored file stays.
            let on_disk = || stored_in(&e["months"][&month]).is_some_and(|f| self.dir.join(key).join(f).exists());
            if stored.is_some_and(|s| *s == sorted) && on_disk() {
                continue;
            }
            fresh.push((month, sorted));
        }
        let infos = if self.packs && req.interval == "1d" && fresh.len() >= PACK_MIN {
            self.write_pack(key, &fresh)?
        } else {
            let infos = fresh.iter().map(|(month, rows)| self.write_chunk_unflushed(key, month, rows)).collect::<Result<Vec<Value>>>()?;
            flush_all(&infos.iter().filter_map(stored_in).map(|f| self.dir.join(key).join(f)).collect::<Vec<_>>())?;
            infos
        };
        for ((month, _), info) in fresh.into_iter().zip(infos) {
            e["months"].as_object_mut().unwrap().insert(month, info);
        }
        e["lastFetchedAt"] = num_value(now_ms());
        self.commit(key, &e)?;
        let all_months: Vec<String> = e["months"].as_object().unwrap().keys().cloned().collect();
        if reset && req.interval == "1m" {
            self.drop_rollup(&req.symbol, req.adjust_check)?;
        }
        // Remove only generated superseded chunks after the replacement index is durable.
        if let Some(cur) = current.get("months").and_then(|m| m.as_object()) {
            self.drop_replaced(key, cur.values(), &e);
        }
        Ok(json!({"reset": reset, "revision": e["revision"], "invalidCandles": invalid.len(), "newIssues": new_issues, "months": if reset { all_months } else { touched }}))
    }

    // ---- orphan sweep (one directory entry per call; the caller pauses between entries) ---------------------------

    /// Returns (files, bytes, paused) where `paused` tells the caller the JS loop would have awaited `pause()`.
    pub fn sweep_item(&self, name: &str, is_file: bool, is_dir: bool, min_age_ms: f64, now: f64) -> (u64, u64, bool) {
        let (mut files, mut bytes) = (0u64, 0u64);
        let drop = |p: &Path, files: &mut u64, bytes: &mut u64| {
            let Ok(md) = fs::metadata(p) else { return };
            let mtime = md.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64() * 1000.0);
            if now - mtime < min_age_ms {
                return;
            }
            if fs::remove_file(p).is_ok() {
                *files += 1;
                *bytes += md.len();
            }
        };
        if is_file {
            if let Some(stem) = name.strip_suffix(".json.gz") {
                if split_series(stem, &["1m", "1d"]).map_or(false, |(s, _, _)| sym_chars(s)) && fs::metadata(self.dir.join(stem).join("index.json")).is_ok() {
                    drop(&self.dir.join(name), &mut files, &mut bytes);
                }
            }
            return (files, bytes, false);
        }
        if !is_dir || !series_dir(name) {
            return (files, bytes, false);
        }
        let dir = self.dir.join(name);
        let _ = self.in_queue(name, || {
            let Ok(text) = fs::read_to_string(dir.join("index.json")) else { return Ok(()) };
            let Ok(idx) = serde_json::from_str::<Value>(&text) else { return Ok(()) };
            let Some(months) = idx.get("months").and_then(|m| m.as_object()) else { return Ok(()) };
            let mut live: HashSet<String> = months.values().filter_map(stored_in).collect();
            if let Some(iss) = idx.get("issues").and_then(|m| m.as_object()) {
                live.extend(iss.values().filter_map(|i| i.get("file").and_then(|f| f.as_str()).map(String::from)));
            }
            for ent in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let n = ent.file_name().to_string_lossy().to_string();
                if (n.ends_with(".json.gz") || is_pack(&n)) && !live.contains(&n) {
                    self.cache().chunks.delete(&format!("{}/{}", name, n));
                    self.cache().rolls.delete(&format!("{}/{}", name, n));
                    drop(&dir.join(&n), &mut files, &mut bytes);
                }
            }
            Ok(())
        });
        (files, bytes, true)
    }

    // ---- rollups ----------------------------------------------------------------------------------------------

    /// Only a missing file means "no summaries yet". An index that cannot be read or parsed is an error, so nothing is
    /// written or removed for that series (it used to count as empty: the next write then orphaned every older month).
    pub fn roll_index(&self, key: &str) -> Result<Value> {
        let text = match fs::read(self.dir.join(key).join("index.json")) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::empty_roll_index()),
            Err(e) => return Err(e.into()),
        };
        match serde_json::from_slice::<Value>(&text) {
            Ok(idx) if idx.get("months").map_or(false, |m| m.is_object()) => Ok(idx),
            _ => bail!("invalid rollup index: {}", key),
        }
    }
    fn empty_roll_index() -> Value {
        json!({"version": 1, "months": {}, "sourceAt": 0})
    }
    /// For reads: an unusable index shows nothing.
    pub fn roll_index_read(&self, key: &str) -> Value {
        self.roll_index(key).unwrap_or_else(|e| {
            self.note(&format!("{}: {}", key, e));
            Self::empty_roll_index()
        })
    }

    pub fn roll_data(&self, key: &str, info: &Value) -> Result<Arc<RollData>> {
        let file = info.get("file").and_then(|f| f.as_str()).ok_or_else(|| anyhow!("rollup month without file"))?;
        let id = format!("{}/{}", key, file);
        if let Some(d) = self.cache().rolls.get(&id) {
            return Ok(d);
        }
        let data = Arc::new(RollData::parse(&gunzip(&fs::read(self.dir.join(key).join(file))?, None)?)?);
        self.cache().rolls.put(id, data.clone());
        Ok(data)
    }

    fn commit_roll_index(&self, key: &str, idx: &Value, old: &[String]) -> Result<()> {
        let dir = self.dir.join(key);
        let tmp = dir.join(format!("index.json.{}.tmp", std::process::id()));
        durable(&tmp, jstr(idx).as_bytes())?;
        fs::rename(&tmp, dir.join("index.json"))?;
        for f in old {
            self.cache().rolls.delete(&format!("{}/{}", key, f));
            let _ = fs::remove_file(dir.join(f));
        }
        Ok(())
    }

    /// Merge summary bars into one stored month (newer values win per bucket), record the writer, stage the replaced file for removal.
    fn write_roll_month(&self, key: &str, idx: &mut Value, month: &str, bars: &[Row], old: &mut Vec<String>, interval: &str, writer: Option<&str>) -> Result<()> {
        let mut data = RollData::default();
        let mut stored = None;
        if let Some(info) = idx["months"].get(month).cloned() {
            match self.roll_month(key, month, &info)? {
                Some(d) => {
                    data = (*d).clone();
                    stored = Some((d, info));
                }
                None => {
                    idx["months"].as_object_mut().unwrap().shift_remove(month);
                }
            }
        }
        let mut merged: Vec<Row> = vec![];
        let mut pos: HashMap<u64, usize> = HashMap::new();
        for r in data.get(interval).iter().chain(bars.iter()) {
            let k = at(r, 0).to_bits();
            match pos.get(&k) {
                Some(&p) => merged[p] = r.clone(),
                None => {
                    pos.insert(k, merged.len());
                    merged.push(r.clone());
                }
            }
        }
        merged.sort_by(|a, b| at(a, 0).partial_cmp(&at(b, 0)).unwrap_or(std::cmp::Ordering::Equal));
        data.set(interval, merged);
        // Unchanged bars (the month before the touched one, mostly): the stored file stays, only the writer record is updated.
        let same = stored.as_ref().is_some_and(|(d, info)| **d == data && info["slim"] == true && info["file"].as_str().is_some_and(|f| self.dir.join(key).join(f).exists()));
        if !same {
            if let Some((_, info)) = stored {
                old.push(info["file"].as_str().unwrap_or("").to_string());
            }
            self.write_roll_data(key, idx, month, &data, old)?;
        }
        if let Some(info) = idx["months"].get_mut(month) {
            note_writer(info, writer, interval, bars);
        }
        Ok(())
    }

    /// Keeps the month's writer record across rewrites (compaction included).
    fn write_roll_data(&self, key: &str, idx: &mut Value, month: &str, data: &RollData, old: &mut Vec<String>) -> Result<()> {
        let writers = idx["months"].get(month).and_then(|i| i.get("writers")).cloned();
        if data.all_count() == 0 {
            if let Some(i) = idx["months"].get(month) {
                old.push(i["file"].as_str().unwrap_or("").to_string());
            }
            idx["months"].as_object_mut().unwrap().shift_remove(month);
            return Ok(());
        }
        let file = format!("{}-{}.json.gz", month, uuid::Uuid::new_v4());
        let bytes = gzip(data.to_json().as_bytes());
        durable(&self.dir.join(key).join(&file), &bytes)?;
        let (mut first, mut last) = (f64::INFINITY, f64::NEG_INFINITY);
        for (_, rows) in &data.0 {
            for r in rows {
                let t = at(r, 0);
                if t < first {
                    first = t;
                }
                if t > last {
                    last = t;
                }
            }
        }
        let mut info = json!({"file": file, "bytes": bytes.len(), "count": data.all_count(), "first": num_value(first), "last": num_value(last), "slim": true, "intervals": data.0.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>()});
        if let Some(w) = writers {
            info.as_object_mut().unwrap().insert("writers".into(), w);
        }
        idx["months"].as_object_mut().unwrap().insert(month.to_string(), info);
        Ok(())
    }

    /// months = None builds every stored minute month.
    pub fn build_rollup(&self, key: &str, months: Option<&[String]>, now: f64) -> Result<()> {
        let source = key.replace("--rollup--", "--1m--");
        self.in_queue(&source, || self.in_queue(key, || self.reloading(&[&source, key], || self.build_rollup_now(key, months, now))))
    }

    pub fn build_rollup_now(&self, key: &str, months: Option<&[String]>, now: f64) -> Result<()> {
        let mut parts = key.split("--");
        let symbol = parts.next().unwrap_or("");
        let kind = parts.nth(1).unwrap_or("");
        let source = format!("{}--1m--{}", symbol, kind);
        let entry = self.manifest(&source)?;
        let empty = Map::new();
        let src_months = entry.get("months").and_then(|m| m.as_object()).unwrap_or(&empty);
        let mut all: Vec<&String> = src_months.keys().collect();
        all.sort();
        let mut wanted: std::collections::BTreeSet<String> = Default::default();
        let list: Vec<String> = match months {
            None => all.iter().map(|s| s.to_string()).collect(),
            Some(m) => m.to_vec(),
        };
        for m in &list {
            wanted.insert(m.clone());
            if let Some(i) = all.iter().position(|x| *x == m) {
                if i > 0 {
                    wanted.insert(all[i - 1].clone());
                }
            }
        }
        let mut idx = self.roll_index(key)?;
        fs::create_dir_all(self.dir.join(key))?;
        let mut old: Vec<String> = vec![];
        let cutoffs = entry.get("minuteCutoffs").cloned();
        struct G {
            b: f64,
            o: f64,
            h: f64,
            l: f64,
            c: f64,
            v: f64,
            wh: f64,
            wl: f64,
            first: f64,
            last: f64,
        }
        for month in &wanted {
            let Some(i) = all.iter().position(|x| *x == month) else { continue }; // no minutes for it: keep the stored month
            // A minute closing at 00:00 of the next month opens in this one, so read the following chunk too.
            let Some(own) = self.month_rows(&source, month, &src_months[month])? else { continue };
            let next_rows = match all.get(i + 1) {
                Some(next) => self.month_rows(&source, next, &src_months[*next])?,
                None => None,
            };
            let mut g: Vec<G> = vec![];
            let mut gi: HashMap<u64, usize> = HashMap::new();
            for c in own.iter().chain(next_rows.iter().flat_map(|r| r.iter().take(2))) {
                let t = c.ms() / 1000.0 - 60.0;
                let (o, h, l, cl) = (js_to_number(&c.openPrice), js_to_number(&c.highPrice), js_to_number(&c.lowPrice), js_to_number(&c.closePrice));
                let v0 = js_to_number(&c.volume);
                let v = if v0.is_nan() { 0.0 } else { v0 };
                if !t.is_finite() || month_of_ms(t * 1000.0) != *month || ![o, h, l, cl].iter().all(|x| x.is_finite()) {
                    continue;
                }
                let b = (t / 900.0).floor() * 900.0;
                let (w0, w1) = wick_bounds(o, h, l, cl);
                match gi.get(&b.to_bits()) {
                    None => {
                        gi.insert(b.to_bits(), g.len());
                        g.push(G { b, o, h, l, c: cl, v, wh: w0, wl: w1, first: t, last: t });
                    }
                    Some(&p) => {
                        let x = &mut g[p];
                        x.h = js_max(x.h, h);
                        x.l = js_min(x.l, l);
                        x.v += v;
                        x.wh = js_max(x.wh, w0);
                        x.wl = js_min(x.wl, w1);
                        if t < x.first {
                            x.first = t;
                            x.o = o;
                        }
                        if t >= x.last {
                            x.last = t;
                            x.c = cl;
                        }
                    }
                }
            }
            let stored = match idx["months"].get(month).cloned() {
                Some(info) => self.roll_month(key, month, &info)?,
                None => None,
            };
            if stored.is_none() {
                idx["months"].as_object_mut().unwrap().shift_remove(month);
            }
            let existing: HashSet<u64> = stored.iter().flat_map(|d| d.get("15m").iter()).map(|r| at(r, 0).to_bits()).collect();
            // Buckets an external source (Alpaca) already wrote stay theirs once they ended more than 16 minutes ago;
            // buckets reaching into the last 16 minutes (Alpaca cannot serve them complete yet) still come from minutes.
            let blocked = external_spans(idx["months"].get(month));
            let settled = now / 1000.0 - FRESH_SEC;
            let cut = vnum(cutoffs.as_ref().and_then(|c| c.get(month)));
            let cut = if cut.is_nan() { 0.0 } else { cut };
            let bars: Vec<Row> = g
                .iter()
                .filter(|x| (x.first == x.b || x.b * 1000.0 >= cut || !existing.contains(&x.b.to_bits())) && !(x.b + 900.0 <= settled && blocked.iter().any(|(a, b)| *a <= x.b && x.b < *b)))
                .map(|x| vec![x.b, x.o, x.h, x.l, x.c, x.v, x.wh, x.wl])
                .collect();
            if !bars.is_empty() {
                self.write_roll_month(key, &mut idx, month, &bars, &mut old, "15m", Some("toss"))?;
            }
        }
        let o = idx.as_object_mut().unwrap();
        o.insert("summaryMinutes".into(), json!(15));
        let lf = vnum(entry.get("lastFetchedAt"));
        o.insert("sourceAt".into(), num_value(if lf.is_nan() || lf == 0.0 { now_ms() } else { lf }));
        o.insert("revision".into(), entry.get("revision").cloned().unwrap_or(Value::Null));
        self.commit_roll_index(key, &idx, &old)
    }

    /// Summary bars from another source (Alpaca 15Min/30Min/1Hour): [t,o,h,l,c,v] UTC open times. They always replace the bucket.
    pub fn merge_rollup_bars(&self, symbol: &str, adjusted: bool, interval: &str, writer: &str, bars: &[Vec<Value>]) -> Result<usize> {
        let step = match interval {
            "15m" => 900.0,
            "30m" => 1800.0,
            "1h" => 3600.0,
            _ => bail!(E_UNIT),
        };
        let key = roll_key(symbol, adjusted);
        self.in_queue(&key, || self.reloading(&[&key], || {
            let mut idx = self.roll_index(&key)?;
            fs::create_dir_all(self.dir.join(&key))?;
            let mut old = vec![];
            let mut groups: Vec<(String, Vec<Row>)> = vec![];
            for b in bars {
                let f = |i: usize| b.get(i).and_then(|v| v.as_f64()).unwrap_or(f64::NAN);
                let (t, o, h, l, c) = (f(0), f(1), f(2), f(3), f(4));
                if ![t, o, h, l, c].iter().all(|x| x.is_finite()) || t % step != 0.0 {
                    continue;
                }
                let v = match b.get(5).and_then(|v| v.as_f64()) {
                    Some(v) if v != 0.0 && !v.is_nan() => v,
                    _ => 0.0,
                };
                let m = month_of_ms(t * 1000.0);
                let (w0, w1) = wick_bounds(o, h, l, c);
                let row = vec![t, o, h, l, c, v, w0, w1];
                match groups.iter_mut().find(|(k, _)| *k == m) {
                    Some(g) => g.1.push(row),
                    None => groups.push((m, vec![row])),
                }
            }
            for (m, list) in &groups {
                self.write_roll_month(&key, &mut idx, m, list, &mut old, interval, Some(writer))?;
            }
            self.commit_roll_index(&key, &idx, &old)?;
            Ok(groups.len())
        }))
    }

    /// Newest bucket open (UTC seconds) a writer recorded for an interval, or None (no record: legacy files).
    pub fn writer_edge(&self, symbol: &str, writer: &str, interval: &str, adjusted: bool) -> Option<f64> {
        let idx = self.roll_index_read(&roll_key(symbol, adjusted));
        let mut edge: Option<f64> = None;
        for info in idx.get("months").and_then(|m| m.as_object()).into_iter().flat_map(|m| m.values()) {
            if let Some(span) = info.get("writers").and_then(|w| w.get(writer)).and_then(|w| w.get(interval)).and_then(|s| s.as_array()) {
                let s1 = span.get(1).and_then(|x| x.as_f64()).unwrap_or(f64::NAN);
                if edge.is_none() || s1 > edge.unwrap() {
                    edge = Some(s1);
                }
            }
        }
        edge
    }

    /// Newest-first walk over rollup months; ascending bars with t < before. Returned as JSON text of the row array.
    pub fn read_rollup(&self, symbol: &str, interval: &str, adjusted: bool, before: f64, limit: f64) -> Result<String> {
        let key = roll_key(symbol, adjusted);
        self.in_queue(&key, || self.reloading(&[&key], || {
            let sec = match interval {
                "15m" => 900.0,
                "30m" => 1800.0,
                "1h" => 3600.0,
                "2h" => 7200.0,
                "4h" => 14400.0,
                _ => return Ok("[]".to_string()),
            };
            let l = limit.ceil();
            let limit = (if l.is_nan() || l == 0.0 { 500.0 } else { l }).min(20000.0).max(1.0) as usize;
            let idx = self.roll_index_read(&key);
            let empty = Map::new();
            let months = idx.get("months").and_then(|m| m.as_object()).unwrap_or(&empty);
            let mut names: Vec<&String> = months.keys().collect();
            names.sort();
            names.reverse();
            let mut rows: Vec<Row> = vec![];
            for month in names {
                let info = &months[month];
                if vnum(info.get("first")) >= before {
                    continue;
                }
                let Some(data) = self.roll_month(&key, month, info)? else { continue };
                let mut src: Vec<Row> = summary_rows(&data, sec).into_iter().filter(|r| at(r, 0) < before).collect();
                src.extend(rows);
                rows = src;
                if rows.len() >= limit + 2 {
                    break;
                }
            }
            let start = rows.len().saturating_sub(limit);
            let mut out = String::new();
            rows_to_json(&mut out, &rows[start..]);
            Ok(out)
        }))
    }

    /// One step of the catch-up pass for a `<sym>--1m--<kind>` folder name: true when a rollup was rebuilt.
    pub fn backfill_step(&self, name: &str) -> Result<bool> {
        let Some((sym, _, kind)) = split_series(name, &["1m"]) else { return Ok(false) };
        let e = self.manifest(name)?;
        let key = roll_key(sym, kind == "adjusted");
        let idx = self.roll_index(&key)?;
        let months_n = e.get("months").and_then(|m| m.as_object()).map_or(0, |m| m.len());
        let lf = vnum(e.get("lastFetchedAt"));
        let lf = if lf.is_nan() { 0.0 } else { lf };
        let same = |a: Option<&Value>, b: Option<&Value>| match (a.and_then(|x| x.as_f64()), b.and_then(|x| x.as_f64())) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        };
        let stale = !same(idx.get("sourceAt"), Some(&num_value(lf))) || !same(idx.get("revision"), e.get("revision")) || !same(idx.get("summaryMinutes"), Some(&json!(15)));
        if months_n > 0 && stale {
            self.build_rollup(&key, None, now_ms())?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn drop_rollup(&self, symbol: &str, adjusted: bool) -> Result<()> {
        let key = roll_key(symbol, adjusted);
        self.in_queue(&key, || {
            self.cache().rolls.delete_prefix(&format!("{}/", key));
            let _ = fs::remove_dir_all(self.dir.join(&key));
            Ok(())
        })
    }

    // ---- pins -------------------------------------------------------------------------------------------------

    pub fn read_pins(&self) -> Vec<Value> {
        fs::read_to_string(self.dir.join("pins.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|p| p.get("pins").and_then(|a| a.as_array()).cloned()).unwrap_or_default()
    }

    pub fn add_pin(&self, symbol: &str, kind: &str, from: &str, to: &str) -> Result<Value> {
        let cut7 = |s: &str| s.chars().take(7).collect::<String>();
        let pin = json!({"symbol": symbol.to_uppercase(), "kind": kind, "from": cut7(from), "to": cut7(to), "at": num_value(now_ms())});
        let mut rest: Vec<Value> = self.read_pins().into_iter().filter(|p| !(p["symbol"] == pin["symbol"] && p["kind"] == pin["kind"] && p["from"] == pin["from"] && p["to"] == pin["to"])).collect();
        rest.push(pin.clone());
        fs::create_dir_all(&self.dir)?;
        let file = self.dir.join("pins.json");
        let tmp = self.dir.join(format!("pins.json.{}.tmp", std::process::id()));
        fs::write(&tmp, jstr(&json!({"version": 1, "pins": rest})))?;
        fs::rename(&tmp, &file)?;
        Ok(pin)
    }

    fn is_pinned(pins: &[Value], symbol: &str, month: &str, kinds: &[&str]) -> bool {
        pins.iter().any(|p| p["symbol"].as_str() == Some(symbol) && p["kind"].as_str().map_or(false, |k| kinds.contains(&k)) && p["from"].as_str().map_or(false, |f| f <= month) && p["to"].as_str().map_or(false, |t| month <= t))
    }

    // ---- coverage / estimates / stats ------------------------------------------------------------------------

    /// What is stored for a symbol (the localized `note` is added by the caller).
    pub fn coverage(&self, symbol: &str) -> Result<Value> {
        let code = symbol.to_uppercase();
        let months_of = |key: &str| -> Vec<String> {
            match self.manifest(key) {
                Ok(e) => {
                    let mut v: Vec<String> = e.get("months").and_then(|m| m.as_object()).map(|m| m.keys().cloned().collect()).unwrap_or_default();
                    v.sort();
                    v
                }
                Err(_) => vec![],
            }
        };
        let m1 = months_of(&format!("{}--1m--adjusted", code));
        let idx = self.roll_index_read(&roll_key(&code, true));
        let empty = Map::new();
        let im = idx.get("months").and_then(|m| m.as_object()).unwrap_or(&empty);
        let mut all: Vec<&String> = im.keys().collect();
        all.sort();
        let has = |m: &String, names: &[&str]| im[m].get("intervals").and_then(|i| i.as_array()).map_or(true, |a| a.iter().any(|x| x.as_str().map_or(false, |s| names.contains(&s))));
        let has_strict = |m: &String, n: &str| im[m].get("intervals").and_then(|i| i.as_array()).map_or(false, |a| a.iter().any(|x| x.as_str() == Some(n)));
        let m30: Vec<&String> = all.iter().filter(|m| has(m, &["15m", "30m"])).cloned().collect();
        let m15: Vec<&String> = all.iter().filter(|m| has_strict(m, "15m")).cloned().collect();
        let h1: Vec<&String> = all.iter().filter(|m| has(m, &["15m", "30m", "1h"])).cloned().collect();
        let d = self.manifest(&format!("{}--1d--adjusted", code)).map(|e| (*e).clone()).unwrap_or_else(|_| json!({"months": {}}));
        let mut dm: Vec<String> = d.get("months").and_then(|m| m.as_object()).map(|m| m.keys().cloned().collect()).unwrap_or_default();
        dm.sort();
        let span = |list: &[&String]| if list.is_empty() { Value::Null } else { json!({"from": list[0], "to": list[list.len() - 1], "months": list.len()}) };
        let mut writers = Map::new();
        for m in &all {
            for w in im[*m].get("writers").and_then(|w| w.as_object()).map(|w| w.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
                let n = writers.get(&w).and_then(|x| x.as_i64()).unwrap_or(0) + 1;
                writers.insert(w, json!(n));
            }
        }
        let m1r: Vec<&String> = m1.iter().collect();
        let daily = if dm.is_empty() {
            Value::Null
        } else {
            let day = |k: &str, m: &String| iso(vnum(d["months"][m].get(k)))[..10].to_string();
            json!({"from": day("first", &dm[0]), "to": day("last", &dm[dm.len() - 1])})
        };
        let pins: Vec<Value> = self.read_pins().into_iter().filter(|p| p["symbol"].as_str() == Some(&code)).collect();
        Ok(json!({"symbol": code, "minute1": span(&m1r), "minute15": span(&m15), "minute30": span(&m30), "hour1": span(&h1), "daily": daily, "writerMonths": writers, "pins": pins}))
    }

    /// Rough full-size estimate per storage level for the settings hint.
    pub fn retention_estimate(&self) -> Value {
        let names: Vec<String> = fs::read_dir(&self.dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        let (mut us, mut kr, mut kr_min, mut daily) = (0f64, 0f64, 0f64, 0f64);
        for n in &names {
            let Some((sym, kind, adj)) = split_series(n, &["1m", "1d", "rollup"]) else { continue };
            if adj != "adjusted" {
                continue;
            }
            let is_kr = sym.as_bytes()[0].is_ascii_digit();
            if kind == "rollup" {
                if is_kr {
                    kr += 1.0
                } else {
                    us += 1.0
                }
            } else if kind == "1d" {
                daily += 1.0;
            } else if is_kr {
                kr_min += 1.0;
            }
        }
        let kb = 1024.0;
        let mut out = Map::new();
        for level in [1, 2, 3] {
            let (q, kd) = retention_of(level);
            let v = (us * 13.5 + kr * 8.5) * kb * q as f64 + kr_min * 110.0 * kb * kd as f64 / 30.4 + daily * 100.0 * kb;
            out.insert(level.to_string(), json!((v + 0.5).floor() as i64));
        }
        json!({"bytes": out, "symbols": {"us": us as i64, "kr": kr as i64, "krMinute": kr_min as i64, "daily": daily as i64}})
    }

    pub fn stats_uncached(&self) -> Value {
        let (mut bytes, mut files, mut candles, mut series, mut rejected) = (0f64, 0i64, 0f64, 0i64, 0f64);
        for ent in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_dir() && series_dir(&name) {
                let _ = (|| -> Result<()> {
                    let cached = self.cache().entries.get(&name);
                    let e: Value = match cached {
                        Some(e) => (*e).clone(),
                        None => serde_json::from_str(&fs::read_to_string(self.dir.join(&name).join("index.json"))?)?,
                    };
                    series += 1;
                    let months = e.get("months").and_then(|m| m.as_object()).ok_or_else(|| anyhow!("months"))?;
                    files += months.values().filter_map(stored_in).collect::<HashSet<_>>().len() as i64;
                    for c in months.values() {
                        bytes += match c.get("bytes").filter(|b| !b.is_null()).and_then(|b| b.as_f64()) {
                            Some(b) => b,
                            None => fs::metadata(self.dir.join(&name).join(c["file"].as_str().unwrap_or("")))?.len() as f64,
                        };
                        candles += c.get("count").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    }
                    for c in e.get("issues").and_then(|m| m.as_object()).into_iter().flat_map(|m| m.values()) {
                        bytes += c.get("bytes").and_then(|x| x.as_f64()).unwrap_or(0.0);
                        files += 1;
                        rejected += c.get("count").and_then(|x| x.as_f64()).unwrap_or(0.0);
                    }
                    Ok(())
                })();
            } else if ft.is_file() && name.ends_with(".json.gz") && fs::metadata(self.dir.join(&name[..name.len() - 8]).join("index.json")).is_err() {
                if let Ok(md) = ent.metadata() {
                    bytes += md.len() as f64;
                    files += 1;
                }
            }
        }
        json!({"files": files, "bytes": num_value(bytes), "candles": num_value(candles), "series": series, "rejectedCandles": num_value(rejected), "freeBytes": free_bytes(&self.dir).map(num_value).unwrap_or(Value::Null)})
    }

    pub fn clear(&self) -> Result<()> {
        // wait for running work on every known key, like the JS promise queues
        let held: Vec<Arc<Mutex<()>>> = {
            let mut l: Vec<(String, Arc<Mutex<()>>)> = self.locks.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            l.sort_by(|a, b| a.0.cmp(&b.0));
            l.into_iter().map(|x| x.1).collect()
        };
        let _guards: Vec<_> = held.iter().map(|m| m.lock().unwrap_or_else(|e| e.into_inner())).collect();
        let sep = std::path::MAIN_SEPARATOR;
        if !self.dir.to_string_lossy().ends_with(&format!("{}chart-history-v1", sep)) {
            bail!(E_PATH);
        }
        for ent in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let p = ent.path();
            if p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            } else {
                let _ = fs::remove_file(&p);
            }
        }
        {
            let mut c = self.cache();
            c.entries.clear();
            c.chunks.clear();
            c.rolls.clear();
        }
        fs::create_dir_all(&self.dir)?;
        Ok(())
    }

    // ---- compaction (per series; the caller loops over folders and pauses) -----------------------------------------

    /// (minuteCut, quarterCut, hourCut) for `now` and a storage level.
    pub fn compact_plan(now: f64, level: i64) -> (f64, f64, f64) {
        (now - 15.0 * 60000.0, month_start_secs(&month_cut(now, 6)), month_start_secs(&month_cut(now, retention_of(level).0)))
    }

    /// Minute series: build summaries, then retire minute originals older than the keep window. Returns (months, freedBytes).
    /// `skip` is true when the series is held/leased/kept by the caller.
    pub fn compact_minute_series(&self, name: &str, now: f64, keep_ms: f64, skip: bool) -> Result<(i64, f64)> {
        let Some((sym, _, kind)) = split_series(name, &["1m"]) else { return Ok((0, 0.0)) };
        let pins = self.read_pins();
        let cut = now - (15.0 * 60000.0f64).max(if keep_ms.is_nan() { 0.0 } else { keep_ms });
        self.in_queue(name, || {
            let e = self.manifest(name)?;
            let empty = Map::new();
            let cur = e.get("months").and_then(|m| m.as_object()).unwrap_or(&empty);
            let months: Vec<&String> = if skip { vec![] } else { cur.iter().filter(|(m, i)| !Self::is_pinned(&pins, sym, m, &["1m"]) && vnum(i.get("first")) < cut + 60000.0).map(|(m, _)| m).collect() };
            if months.is_empty() {
                return Ok((0, 0.0));
            }
            let rk = roll_key(sym, kind == "adjusted");
            let ms: Vec<String> = months.iter().map(|m| m.to_string()).collect();
            self.in_queue(&rk, || self.build_rollup_now(&rk, Some(&ms), now))?;
            let mut next: Value = (*e).clone();
            let mut retired: Vec<Value> = vec![];
            let (mut count, mut freed) = (0i64, 0.0f64);
            let mut gone = false;
            for month in &months {
                let info = &cur[*month];
                let Some(all) = self.month_rows(name, month, info)? else {
                    next["months"].as_object_mut().unwrap().shift_remove(month.as_str());
                    gone = true;
                    continue;
                };
                let rows: Vec<Candle> = all.iter().filter(|c| c.ms() - 60000.0 >= cut).cloned().collect();
                if rows.len() as f64 == vnum(info.get("count")) {
                    continue;
                }
                retired.push(info.clone());
                let o = next.as_object_mut().unwrap();
                if !o.get("minuteCutoffs").map_or(false, |m| m.is_object()) {
                    o.insert("minuteCutoffs".into(), json!({}));
                }
                next["minuteCutoffs"].as_object_mut().unwrap().insert(month.to_string(), num_value(cut));
                if !rows.is_empty() {
                    let ni = self.write_chunk(name, month, &rows)?;
                    next["months"].as_object_mut().unwrap().insert(month.to_string(), ni);
                } else {
                    next["months"].as_object_mut().unwrap().shift_remove(month.as_str());
                }
                count += 1;
            }
            if retired.is_empty() && !gone {
                return Ok((count, freed));
            }
            if !retired.is_empty() {
                next.as_object_mut().unwrap().insert("compactedBefore".into(), json!(iso(cut)));
            }
            self.commit(name, &next)?;
            for info in retired {
                if let Some(f) = info.get("file").and_then(|f| f.as_str()) {
                    self.cache().chunks.delete(&format!("{}/{}", name, f));
                    let _ = fs::remove_file(self.dir.join(name).join(f));
                }
                let b = vnum(info.get("bytes"));
                freed += if b.is_nan() { 0.0 } else { b };
            }
            Ok((count, freed))
        })
    }

    /// Rollup series: drop 15m/30m/1h rows older than the storage level's depth into daily candles, drop redundant coarse rows.
    /// Returns the number of rewritten months.
    pub fn compact_rollup_series(&self, name: &str, level: i64, now: f64, keep30: bool) -> Result<i64> {
        let Some((sym, _, kind)) = split_series(name, &["rollup"]) else { return Ok(0) };
        let pins = self.read_pins();
        let hour_cut = month_start_secs(&month_cut(now, retention_of(level).0));
        let adjusted = kind == "adjusted";
        self.in_queue(name, || {
            let mut idx = self.roll_index(name)?;
            let mut gone = false;
            let mut old: Vec<String> = vec![];
            let mut pruned = 0i64;
            let mut month_names: Vec<String> = idx.get("months").and_then(|m| m.as_object()).map(|m| m.keys().cloned().collect()).unwrap_or_default();
            month_names.sort();
            for month in month_names.clone() {
                if keep30 || Self::is_pinned(&pins, sym, &month, &["1m", "30m"]) {
                    continue;
                }
                let Some(info) = idx["months"].get(&month).cloned() else { continue };
                let Some(data) = self.roll_month(name, &month, &info)? else {
                    idx["months"].as_object_mut().unwrap().shift_remove(&month);
                    gone = true;
                    continue;
                };
                let covered = coarse_covered(&data, &info);
                // Plan A: 15m lives as long as hours did; 1h is no longer derived and stored, only legacy rows 15m does not cover remain.
                let quarters: Vec<Row> = data.get("15m").iter().filter(|r| at(r, 0) >= hour_cut).cloned().collect();
                let legacy: Vec<Row> = data.get("30m").iter().filter(|r| at(r, 0) >= hour_cut && !covered(r, 1800.0)).cloned().collect();
                let hours: Vec<Row> = data.get("1h").iter().filter(|r| at(r, 0) >= hour_cut && !covered(r, 3600.0)).cloned().collect();
                let mut older: Vec<Row> = summary_rows(&session_data(&data, sym), 3600.0).into_iter().filter(|r| at(r, 0) < hour_cut).collect();
                if !older.is_empty() {
                    let last_day = local_day(at(older.last().unwrap(), 0), sym);
                    let mut months_sorted: Vec<String> = idx["months"].as_object().unwrap().keys().cloned().collect();
                    months_sorted.sort();
                    let pos = months_sorted.iter().position(|m| *m == month);
                    if let Some(next_month) = pos.and_then(|p| months_sorted.get(p + 1)) {
                        let nd = self.roll_month(name, next_month, &idx["months"][next_month])?;
                        let tail = nd.iter().flat_map(|nd| summary_rows(&session_data(nd, sym), 3600.0)).filter(|r| at(r, 0) < hour_cut && local_day(at(r, 0), sym) == last_day);
                        older.extend(tail);
                    }
                }
                if !older.is_empty() {
                    let mut days: Vec<(f64, Row)> = vec![];
                    for r in &older {
                        let time = local_day(at(r, 0), sym);
                        match days.iter_mut().find(|(t, _)| *t == time) {
                            None => {
                                let mut b = r.clone();
                                b[0] = time;
                                days.push((time, b));
                            }
                            Some((_, x)) => {
                                x[2] = js_max(x[2], at(r, 2));
                                x[3] = js_min(x[3], at(r, 3));
                                x[4] = at(r, 4);
                                x[5] += at(r, 5);
                            }
                        }
                    }
                    let stored = self.read(&ReadReq { symbol: sym.to_string(), interval: "1d".into(), adjusted, before: f64::INFINITY, limit: 50000.0 })?;
                    let mut have: HashSet<i64> = HashSet::new();
                    stored.each(|c| {
                        have.insert(c.ms() as i64);
                    });
                    let candles: Vec<Value> = days
                        .iter()
                        .filter(|(t, _)| !have.contains(&((*t * 1000.0) as i64)))
                        .map(|(t, r)| json!({"timestamp": iso(*t * 1000.0), "openPrice": num_value(at(r, 1)), "highPrice": num_value(at(r, 2)), "lowPrice": num_value(at(r, 3)), "closePrice": num_value(at(r, 4)), "volume": num_value(at(r, 5))}))
                        .collect();
                    if !candles.is_empty() {
                        self.merge(&MergeReq { symbol: sym.to_string(), interval: "1d".into(), key_adjusted: adjusted, adjust_check: adjusted, skip_adjust_check: true }, &candles)?;
                    }
                }
                let mut next = RollData::default();
                if !quarters.is_empty() {
                    next.0.push(("15m".into(), quarters));
                }
                if !legacy.is_empty() {
                    next.0.push(("30m".into(), legacy));
                }
                if !hours.is_empty() {
                    next.0.push(("1h".into(), hours));
                }
                if data.to_json() == next.to_json() {
                    continue;
                }
                old.push(info["file"].as_str().unwrap_or("").to_string());
                self.write_roll_data(name, &mut idx, &month, &next, &mut old)?;
                pruned += 1;
            }
            if !old.is_empty() || gone {
                let mut seen = HashSet::new();
                let uniq: Vec<String> = old.into_iter().filter(|f| seen.insert(f.clone())).collect();
                self.commit_roll_index(name, &idx, &uniq)?;
            }
            Ok(pruned)
        })
    }

    /// Re-write every chunk of a series (read, gzip, fsync, new index), 16 files at a time. Used by migrations and the benchmark.
    pub fn rewrite_series(&self, key: &str) -> Result<usize> {
        self.in_queue(key, || {
            let e = self.manifest(key)?;
            let mut next: Value = (*e).clone();
            let months: Vec<String> = next["months"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
            let infos: Vec<Value> = months.iter().map(|m| next["months"][m].clone()).collect();
            let refs: Vec<(&str, &Value)> = months.iter().map(|m| m.as_str()).zip(infos.iter()).collect();
            let mut n = 0;
            for batch in 0..(refs.len() + 15) / 16 {
                let lo = batch * 16;
                let hi = ((batch + 1) * 16).min(refs.len());
                let rows = self.chunks_parallel(key, &refs[lo..hi])?;
                let written: Vec<Result<Option<Value>>> = std::thread::scope(|s| {
                    let hs: Vec<_> = rows
                        .iter()
                        .enumerate()
                        .map(|(i, r)| {
                            let m = &months[lo + i];
                            s.spawn(move || r.as_ref().map(|r| self.write_chunk(key, m, r)).transpose())
                        })
                        .collect();
                    hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("writer panicked")))).collect()
                });
                for (i, w) in written.into_iter().enumerate() {
                    let map = next["months"].as_object_mut().unwrap();
                    match w? {
                        Some(info) => {
                            map.insert(months[lo + i].clone(), info);
                            n += 1;
                        }
                        None => {
                            map.shift_remove(&months[lo + i]);
                        }
                    }
                }
            }
            self.commit(key, &next)?;
            self.drop_replaced(key, infos.iter(), &next);
            Ok(n)
        })
    }
}

#[cfg(windows)]
fn free_bytes(dir: &Path) -> Option<f64> {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn GetDiskFreeSpaceExW(dir: *const u16, avail: *mut u64, total: *mut u64, free: *mut u64) -> i32;
    }
    let w: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let (mut a, mut t, mut f) = (0u64, 0u64, 0u64);
    // SAFETY: valid NUL-terminated wide string and three valid out pointers.
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut a, &mut t, &mut f) };
    if ok != 0 {
        Some(a as f64)
    } else {
        None
    }
}
#[cfg(not(windows))]
fn free_bytes(_dir: &Path) -> Option<f64> {
    None
}

#[cfg(test)]
mod short_day_tests {
    use super::*;
    #[test]
    fn rule_gives_the_published_days() {
        let mut got = vec![];
        for day in 18628..21915 {
            let (y, m, d) = civil_from_days(day); // 2021-01-01 .. 2029-12-31
            let date = format!("{:04}-{:02}-{:02}", y, m, d);
            if us_session_end(&date) == 780 {
                got.push(date);
            }
        }
        // NYSE's published calendars (2021-2028), then the rule for 2029
        let want = ["2021-11-26", "2022-11-25", "2023-07-03", "2023-11-24", "2024-07-03", "2024-11-29", "2024-12-24", "2025-07-03", "2025-11-28", "2025-12-24", "2026-11-27", "2026-12-24", "2027-11-26", "2028-07-03", "2028-11-24", "2029-07-03", "2029-11-23", "2029-12-24"];
        assert_eq!(got, want);
        assert_eq!(us_session_end(""), 960);
        assert_eq!(us_session_end("2026-12-2\u{e9}"), 960);
    }
}

#[cfg(test)]
mod entry_cache_tests {
    use super::*;
    fn idx(i: usize) -> Value {
        let mut months = Map::new();
        for m in 0..(20 + i % 300) {
            months.insert(format!("{:04}-{:02}", 1990 + m / 12, m % 12 + 1), json!({"file": format!("{:04}-x.json.gz", m), "bytes": 1234 + i, "count": 21, "first": 1.5e12 + i as f64, "last": 0.1 + m as f64}));
        }
        json!({"version": 2, "revision": i, "lastFetchedAt": 1.7e12 + 0.25, "months": months})
    }
    #[test]
    fn two_tiers_return_the_stored_values() {
        let mut e = Entries::new();
        let n = ENTRY_CAP + 600;
        for i in 0..n {
            e.insert(format!("k{i}"), Arc::new(idx(i)));
            assert!(e.hot_bytes <= HOT_BYTES + 200_000);
        }
        assert!(e.cold.len() <= ENTRY_CAP + ENTRY_CAP / 4);
        // the newest entries are all answered, from either tier, with the same value
        for i in (n - ENTRY_CAP)..n {
            assert_eq!(*e.get(&format!("k{i}")).expect("cached"), idx(i), "k{i}");
        }
        assert!(e.hot_bytes <= HOT_BYTES + 200_000);
        // a replaced entry answers the new value; a removed one is gone
        e.insert("k5000".into(), Arc::new(json!({"version": 2, "months": {}})));
        e.insert("k5000".into(), Arc::new(idx(7)));
        assert_eq!(*e.get("k5000").unwrap(), idx(7));
        e.remove("k5000");
        assert!(e.get("k5000").is_none());
        e.clear();
        assert!(e.get(&format!("k{}", n - 1)).is_none());
        assert_eq!(e.hot_bytes, 0);
    }
}

#[cfg(test)]
mod unchanged_month_tests {
    use super::*;
    fn day(d: u32, close: &str) -> Value {
        json!({"timestamp": format!("2024-03-{d:02}T00:00:00.000+09:00"), "openPrice": "100", "highPrice": "120", "lowPrice": "90", "closePrice": close, "volume": "5"})
    }
    #[test]
    fn same_candles_keep_the_file() {
        let dir = std::env::temp_dir().join(format!("penny-unchanged-{}", uuid::Uuid::new_v4()));
        let s = HistoryStore::new(&dir.to_string_lossy());
        let req = MergeReq { symbol: "005930".into(), interval: "1d".into(), key_adjusted: true, adjust_check: true, skip_adjust_check: false };
        let key = key_for("005930", "1d", true).unwrap();
        let file = || {
            let v: Value = serde_json::from_slice(&fs::read(dir.join(&key).join("index.json")).unwrap()).unwrap();
            v["months"]["2024-03"]["file"].as_str().unwrap().to_string()
        };
        s.merge(&req, &[day(4, "101"), day(5, "102")]).unwrap();
        let first = file();
        s.merge(&req, &[day(5, "102")]).unwrap();
        assert_eq!(file(), first, "nothing new: not rewritten");
        s.merge(&req, &[day(6, "103")]).unwrap();
        let second = file();
        assert_ne!(second, first, "a new day is written");
        assert!(!dir.join(&key).join(&first).exists());
        s.merge(&req, &[day(6, "104")]).unwrap();
        let third = file();
        assert_ne!(third, second, "a changed close is written");
        fs::remove_file(dir.join(&key).join(&third)).unwrap();
        let _ = s.merge(&req, &[day(6, "104")]);
        assert!(dir.join(&key).join(file()).exists(), "a lost file is written again");
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod pack_tests {
    use super::*;
    fn days(months: usize, close: f64) -> Vec<Value> {
        (0..months).flat_map(|m| (1..=21).map(move |d| json!({"timestamp": format!("{:04}-{:02}-{d:02}T00:00:00.000-05:00", 1995 + m / 12, m % 12 + 1), "openPrice": format!("{:.4}", 100.0 + (m * d) as f64 * 0.37), "highPrice": format!("{:.4}", 9000.0 + (m + d) as f64 * 0.11), "lowPrice": "1.25", "closePrice": format!("{:.4}", close + (m * 7 + d) as f64 * 0.13), "volume": format!("{}", 1000000 + m * 7919 * d)}))).collect()
    }
    fn req(symbol: &str) -> MergeReq {
        MergeReq { symbol: symbol.into(), interval: "1d".into(), key_adjusted: true, adjust_check: false, skip_adjust_check: true }
    }
    fn read(s: &HistoryStore) -> String {
        s.read(&ReadReq { symbol: "AAPL".into(), interval: "1d".into(), adjusted: true, before: f64::INFINITY, limit: 50000.0 }).unwrap().to_value()["candles"].to_string()
    }
    fn names(d: &Path) -> Vec<String> {
        let mut n: Vec<String> = fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        n.sort();
        n
    }
    #[test]
    fn packed_months_read_change_export_and_clean_up() {
        let root = std::env::temp_dir().join(format!("penny-pack-{}", uuid::Uuid::new_v4()));
        let (a, b, c) = (root.join("a"), root.join("b"), root.join("c"));
        let open = |d: &Path, packs| { let mut s = HistoryStore::new(&d.to_string_lossy()); s.packs = packs; s };
        let (packed, plain) = (open(&a, true), open(&b, false));
        for s in [&packed, &plain] {
            s.merge(&req("AAPL"), &days(40, 50.0)).unwrap();
        }
        let key = key_for("AAPL", "1d", true).unwrap();
        let (ka, kb, kc) = (a.join(&key), b.join(&key), c.join(&key));
        assert_eq!((names(&ka).len(), names(&kb).len()), (2, 41));
        assert_eq!(read(&open(&a, true)), read(&open(&b, false)));
        assert_eq!(read(&open(&a, false)), read(&plain), "a store that does not pack reads packs");
        // one changed month: a file of its own, the pack stays for the others
        let one = [json!({"timestamp": "1996-02-03T00:00:00.000-05:00", "openPrice": "5", "highPrice": "7", "lowPrice": "4", "closePrice": "6", "volume": "9"})];
        for s in [&packed, &plain] {
            s.merge(&req("AAPL"), &one).unwrap();
        }
        assert_eq!(names(&ka).len(), 3);
        assert_eq!(read(&open(&a, true)), read(&plain));
        // export: the plain format, which a store without any pack support reads
        let (index, files) = unpacked(&ka).unwrap().unwrap();
        assert!(!index.contains("pack") && !index.contains("\"at\"") && files.len() == 39 && unpacked(&kb).unwrap().is_none());
        fs::create_dir_all(&kc).unwrap();
        fs::write(kc.join("index.json"), index).unwrap();
        for (n, bytes) in files {
            fs::write(kc.join(n), bytes).unwrap();
        }
        for n in names(&ka).iter().filter(|n| n.ends_with(".json.gz")) {
            fs::copy(ka.join(n), kc.join(n)).unwrap();
        }
        assert_eq!(read(&open(&c, false)), read(&plain));
        assert_eq!(packed.stats_uncached()["files"], 2);
        // an orphan pack is swept, the one in use is not
        fs::write(ka.join("pack-0123456789ab.bin"), b"x").unwrap();
        assert_eq!(packed.sweep_item(&key, false, true, 0.0, now_ms() + 1000.0).0, 1);
        assert_eq!(read(&open(&a, true)), read(&plain));
        // the same candles again write nothing; new prices everywhere replace the pack
        let before = names(&ka);
        let mut same = days(40, 50.0);
        same.retain(|c| !c["timestamp"].as_str().unwrap().starts_with("1996-02-03"));
        packed.merge(&req("AAPL"), &same).unwrap();
        assert_eq!(names(&ka), before);
        for s in [&packed, &plain] {
            s.merge(&req("AAPL"), &days(40, 51.0)).unwrap();
        }
        assert_eq!(names(&ka).len(), 2);
        assert_eq!(read(&open(&a, true)), read(&plain));
        // a pack that is gone: its months count as absent and the next download writes them again
        fs::remove_file(ka.join(names(&ka).into_iter().find(|n| is_pack(n)).unwrap())).unwrap();
        let (index, files) = unpacked(&ka).unwrap().unwrap();
        assert!(files.is_empty() && !index.contains("pack"));
        let s = open(&a, true);
        assert_eq!(read(&s), "[]");
        s.merge(&req("AAPL"), &days(40, 51.0)).unwrap();
        assert_eq!(read(&open(&a, true)), read(&plain));
        fs::remove_dir_all(&root).unwrap();
    }
    /// What macOS counts for a first download (its report comes at 2147 MB in a day): `cargo test -- --nocapture counted`.
    #[cfg(target_os = "macos")]
    #[test]
    fn counted_writes_of_a_first_download() {
        extern "C" {
            fn proc_pid_rusage(pid: i32, flavor: i32, buf: *mut u64) -> i32;
        }
        let counted = || {
            let mut b = [0u64; 80];
            assert_eq!(unsafe { proc_pid_rusage(std::process::id() as i32, 4, b.as_mut_ptr()) }, 0);
            b[29] as f64 / 1e6
        };
        let mut per = vec![];
        for packs in [false, true] {
            let root = std::env::temp_dir().join(format!("penny-count-{}", uuid::Uuid::new_v4()));
            let mut s = HistoryStore::new(&root.to_string_lossy());
            s.packs = packs;
            let (rows, from) = (days(254, 50.0), counted());
            for i in 0..40 {
                s.merge(&req(&format!("T{i}")), &rows).unwrap();
            }
            per.push((counted() - from) / 40.0);
            println!("packs {packs}: {:.3} MB counted per symbol of 254 months, {:.0} MB for 4300 symbols", per[per.len() - 1], per[per.len() - 1] * 4300.0);
            fs::remove_dir_all(&root).unwrap();
        }
        assert!(per[1] * 5.0 < per[0], "{per:?}");
    }
}
