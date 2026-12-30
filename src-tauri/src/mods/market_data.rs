//! Port of `market-data/{stores,sources,merge,rollup-daily,engine}.cjs` (coverage.cjs: `market_data_coverage.rs`).
//! The market data engine is the only place that opens history stores (`history_store::Store`, one per folder) and
//! merges daily candles across stores at read time. `market_of` / `day_key` / `candle_day` / `last_session` are the
//! rust-core port (`rust-core/src/market_data_port.rs`, included by path, as yahoo_daily / breadth_universe do).
//!
//! Public API (names = JS names in snake_case; requests are the JS objects as `serde_json::Value`, errors the JS texts):
//! - `engine() -> Arc<Engine>`: the app's engine (userData = `ipc::user_data_dir()` / the host ctx), `Engine::new(user_data)`.
//! - `Engine.stores: Stores`: `use_main_root(root) -> Arc<Store>`, `main_dir()`, `main()`, `alpaca_dir()`, `alpaca()`,
//!   `yahoo_dir()`, `yahoo()`, `broker_dir(scope)`, `broker(scope)`, `at(dir)`, `broker_scopes().await -> Vec<String>`,
//!   `has_series(dir, key).await -> Option<String>` (stamp `size:mtimeMs`), `user_data()`.
//! - `get_bars(&req, scope: Option<&str>).await -> Result<Value>` (1d adjusted: merged `{candles,source:'merged',sources}`,
//!   else the scope's / main store's `read`), `get_rollup(&req)`, `write(&req, &data, scope)`,
//!   `read_layers(symbol, scope, limit: Option<Value>, known: Option<&dyn Fn(&str)->bool>) -> Layers {layers, stamp, hit}`,
//!   `daily_merged(&req /*{symbol,limit,before,scope,rollupFill}*/)`, `merged_series(symbol, scope, rollup_fill) -> Merged`,
//!   `latest_daily(symbol, limit: f64) -> Vec<Value>`, `get_daily(&req /*{symbol,limit,referenceDates}*/) -> Value`,
//!   `ensure(req, Option<hub_common::EnsureOpts>) -> Result<Value, hub_common::ApiErr>` (= `coverage().ensure`), `source_dirs() -> Vec<PathBuf>`, `coverage() -> Arc<Coverage>`.
//! - pure: `merge_daily(&layers, market)`, `gaps(..)`, `canonical(day, market)`, `rollup_daily(store, symbol, months)`,
//!   `aggregate_local(..)`, `months_for(..)`, `session_end(date)`, `daily_layers(..)`, `us_history_source(alpaca, toss)`.
//! Differences: none known in results. `readLayers` returns a struct instead of an array with a `stamp` property.
//! The clock is `Date.now()` unless `PENNY_FIXED_NOW_MS` freezes it (contract tests).
use super::history_store::{date_parse, js_number, key_for, now_ms, num, Store};
pub use super::market_data_coverage::{ApiErr, Coverage, EnsureOpts, Fetcher};
#[allow(unused_imports)]
use super::market_data_coverage::Cancelled;
use super::market_common::truthy;
use crate::jsutil::js_string;
use jiff::{tz::TimeZone, Timestamp};
use penny_core::history_store::util::{iso, parse_date};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

#[path = "../../../rust-core/src/market_data_port.rs"]
pub mod md_port;

pub const SUB: &str = "chart-history-v1";
pub const YAHOO: &str = "yahoo-daily-v1";
/// intraday summaries are kept for two years (history-store); a little margin
const ROLLUP_SPAN: f64 = 27.0 * 31.0 * 86_400_000.0;

pub fn upper(v: Option<&Value>) -> String {
    match v {
        Some(x) if truthy(x) => js_string(x).to_uppercase(),
        _ => String::new(),
    }
}
pub fn market_of(symbol: &str) -> &'static str {
    md_port::market_of(symbol)
}
/// `dayKey(ms, market)`; Err = Intl's RangeError for an invalid time.
pub fn day_key(ms: f64, market: &str) -> Result<String, String> {
    md_port::day_key(ms, market).ok_or_else(|| "Invalid time value".to_string())
}
pub fn candle_day(timestamp: &Value, ms: f64, market: &str) -> Result<String, String> {
    md_port::candle_day(&js_string(timestamp), ms, market).ok_or_else(|| "Invalid time value".to_string())
}
pub fn is_kr_index(symbol: &str) -> bool {
    symbol == "KOSPI" || symbol == "KOSDAQ"
}
pub fn us_history_source(alpaca: bool, toss: bool) -> &'static str {
    if alpaca {
        "alpaca"
    } else if toss {
        "toss"
    } else {
        "yahoo"
    }
}
fn ny() -> &'static TimeZone {
    static Z: OnceLock<TimeZone> = OnceLock::new();
    Z.get_or_init(|| TimeZone::get("America/New_York").unwrap_or(TimeZone::UTC))
}
fn utc_day(ms: f64) -> String {
    iso(ms)[..10].to_string()
}

/// `path.resolve(p)`: absolute, `.`/`..` folded.
pub fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            o => out.push(o),
        }
    }
    out
}
/// Node's `stat.mtimeMs`.
pub fn mtime_ms(md: &std::fs::Metadata) -> f64 {
    md.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs() as f64 * 1000.0 + d.subsec_nanos() as f64 / 1e6)
}
/// `String(n)` of a JS number.
pub fn js_num_str(f: f64) -> String {
    crate::jsutil::js_num(f)
}
/// `arr.slice(-n)` with JS ToIntegerOrInfinity rules.
pub fn slice_tail<T: Clone>(v: &[T], n: f64) -> Vec<T> {
    let start = if n.is_nan() { 0.0 } else { -n.trunc() };
    let len = v.len() as f64;
    let s = if start < 0.0 { (len + start).max(0.0) } else { start.min(len) };
    v[s as usize..].to_vec()
}

// ---------------------------------------------------------------------------------------------------------------
// stores.cjs

pub struct Stores {
    user_data: PathBuf,
    open: Mutex<HashMap<PathBuf, Arc<Store>>>,
    main_path: Mutex<Option<PathBuf>>,
    scope_memo: Mutex<Option<(f64, Vec<String>)>>,
    stamps: Mutex<HashMap<String, String>>,
}

impl Stores {
    pub fn new(user_data: PathBuf) -> Stores {
        Stores { user_data, open: Mutex::new(HashMap::new()), main_path: Mutex::new(None), scope_memo: Mutex::new(None), stamps: Mutex::new(HashMap::new()) }
    }
    pub fn user_data(&self) -> &Path {
        &self.user_data
    }
    /// One shared store per folder.
    pub fn at(&self, dir: &Path) -> Arc<Store> {
        let dir = resolve(dir);
        self.open.lock().unwrap().entry(dir.clone()).or_insert_with(|| Store::new(&dir)).clone()
    }
    /// After an import: every open store reads its indexes from the disk again. An index still in memory would be written over the
    /// imported one by the next download.
    pub fn forget_all(&self) {
        for s in self.open.lock().unwrap().values() {
            s.forget_all();
        }
    }
    /// toss-backend resolves the root once at start-up (a location change relaunches the app).
    pub fn use_main_root(&self, root: &Path) -> Arc<Store> {
        *self.main_path.lock().unwrap() = Some(resolve(&root.join(SUB)));
        self.main()
    }
    pub fn main_dir(&self) -> PathBuf {
        if let Some(p) = self.main_path.lock().unwrap().clone() {
            return p;
        }
        let mut root = self.user_data.clone();
        if let Some(c) = super::market_common::read_json(&self.user_data.join("history-location.json")) {
            if let Some(r) = c.get("root").and_then(|r| r.as_str()) {
                if Path::new(r).is_absolute() {
                    root = PathBuf::from(r);
                }
            }
        }
        root.join(SUB)
    }
    pub fn main(&self) -> Arc<Store> {
        self.at(&self.main_dir())
    }
    pub fn alpaca_dir(&self) -> PathBuf {
        self.user_data.join("market-data").join("alpaca-daily").join(SUB)
    }
    pub fn alpaca(&self) -> Arc<Store> {
        self.at(&self.alpaca_dir())
    }
    pub fn yahoo_dir(&self) -> PathBuf {
        self.user_data.join("broker-history").join(YAHOO).join(SUB)
    }
    pub fn yahoo(&self) -> Arc<Store> {
        self.at(&self.yahoo_dir())
    }
    pub fn broker_dir(&self, scope: &str) -> PathBuf {
        self.user_data.join("broker-history").join(scope).join(SUB)
    }
    pub fn broker(&self, scope: &str) -> Arc<Store> {
        self.at(&self.broker_dir(scope))
    }
    /// broker-history/<scope> folders (free and broker modes). Listed at most once a minute.
    pub async fn broker_scopes(&self) -> Vec<String> {
        if let Some((at, list)) = self.scope_memo.lock().unwrap().clone() {
            if now_ms() - at < 60e3 {
                return list;
            }
        }
        let dir = self.user_data.join("broker-history");
        let mut list: Vec<String> = tokio::task::spawn_blocking(move || {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n != YAHOO && scope_name_ok(n))
                .collect()
        })
        .await
        .unwrap_or_default();
        list.sort();
        *self.scope_memo.lock().unwrap() = Some((now_ms(), list.clone()));
        list
    }
    /// Does the series exist (index or legacy single file)? When its index changed on disk since the last look, the
    /// cached manifest is dropped so the read is current. Returns the stamp `size:mtimeMs`.
    pub async fn has_series(&self, dir: &Path, key: &str) -> Option<String> {
        let dir = resolve(dir);
        for file in [dir.join(key).join("index.json"), dir.join(format!("{key}.json.gz"))] {
            let Ok(md) = tokio::fs::metadata(&file).await else { continue };
            let id = format!("{}|{}", dir.to_string_lossy(), key);
            let stamp = format!("{}:{}", md.len(), js_num_str(mtime_ms(&md)));
            let old = self.stamps.lock().unwrap().get(&id).cloned();
            if old.as_ref().is_some_and(|o| *o != stamp) {
                if let Some(s) = self.open.lock().unwrap().get(&dir) {
                    s.forget(key);
                }
            }
            let mut st = self.stamps.lock().unwrap();
            st.insert(id, stamp.clone());
            if st.len() > 50000 {
                st.clear();
            }
            return Some(stamp);
        }
        None
    }
}
/// `/^[a-z0-9][a-z0-9-]{0,80}$/`
fn scope_name_ok(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty() && b.len() <= 81 && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) && b[1..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

// ---------------------------------------------------------------------------------------------------------------
// sources.cjs

#[derive(Clone, Debug, PartialEq)]
pub enum Which {
    Main,
    Alpaca,
    Yahoo,
    Broker(String),
}
#[derive(Clone, Debug)]
pub struct LayerDef {
    pub name: String,
    pub dir: PathBuf,
    pub which: Which,
    pub preferred: Option<bool>,
}
impl LayerDef {
    pub fn store(&self, s: &Stores) -> Arc<Store> {
        match &self.which {
            Which::Main => s.main(),
            Which::Alpaca => s.alpaca(),
            Which::Yahoo => s.yahoo(),
            Which::Broker(x) => s.broker(x),
        }
    }
}

/// Which stored source is the reference for a symbol, and in which order the others may fill its missing days.
pub async fn daily_layers(stores: &Stores, symbol: &str, scope: Option<&str>, us_source: &str) -> Result<Vec<LayerDef>, String> {
    let scopes = stores.broker_scopes().await;
    let ordered: Vec<String> = match scope.filter(|s| !s.is_empty() && scopes.iter().any(|x| x == s)) {
        Some(s) => std::iter::once(s.to_string()).chain(scopes.iter().filter(|x| *x != s).cloned()).collect(),
        None => scopes.clone(),
    };
    let brokers: Vec<LayerDef> = ordered.iter().map(|s| LayerDef { name: format!("broker:{s}"), dir: stores.broker_dir(s), which: Which::Broker(s.clone()), preferred: None }).collect();
    let main = LayerDef { name: "main".into(), dir: stores.main_dir(), which: Which::Main, preferred: None };
    let yahoo = LayerDef { name: "yahoo".into(), dir: stores.yahoo_dir(), which: Which::Yahoo, preferred: None };
    let up = symbol.to_uppercase();
    if market_of(symbol) == "KR" {
        let mut v = vec![main];
        if is_kr_index(&up) {
            v.push(yahoo);
        }
        v.extend(brokers);
        return Ok(v);
    }
    let alpaca = LayerDef { name: "alpaca".into(), dir: stores.alpaca_dir(), which: Which::Alpaca, preferred: Some(us_source == "alpaca") };
    if us_source == "alpaca" {
        let mut v = vec![alpaca, main];
        v.extend(brokers);
        v.push(yahoo);
        return Ok(v);
    }
    if us_source == "toss" {
        let mut v = vec![LayerDef { preferred: Some(true), ..main }, alpaca];
        v.extend(brokers);
        v.push(yahoo);
        return Ok(v);
    }
    let key = key_for(&json!({"symbol": symbol, "interval": "1d"}))?;
    let mut v = vec![yahoo];
    if stores.has_series(&alpaca.dir, &key).await.is_some() {
        v.push(alpaca);
    }
    v.push(main);
    v.extend(brokers);
    Ok(v)
}

// ---------------------------------------------------------------------------------------------------------------
// merge.cjs

/// `canonical(day, market)`: the one timestamp every merged candle of that day gets.
pub fn canonical(day: &str, market: &str) -> String {
    static MEMO: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    if market == "KR" {
        return format!("{day}T00:00:00.000+09:00");
    }
    let memo = MEMO.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(v) = memo.lock().unwrap().get(day) {
        return v.clone();
    }
    let mut v = format!("{day}T05:00:00.000Z");
    for h in [4, 5] {
        let t = parse_date(&format!("{day}T0{h}:00:00.000Z"));
        if let Ok(ts) = Timestamp::from_millisecond(t as i64) {
            if t.is_finite() && ts.to_zoned(ny().clone()).hour() == 0 {
                v = iso(t);
                break;
            }
        }
    }
    let mut m = memo.lock().unwrap();
    if m.len() > 20000 {
        m.clear();
    }
    m.insert(day.to_string(), v.clone());
    v
}

#[derive(Clone, Debug, Default)]
pub struct Layer {
    pub name: String,
    pub preferred: Option<bool>,
    pub candles: Vec<Value>,
    pub error: Option<String>,
    /// rebuilt from intraday summaries: never the reference
    pub fill_only: bool,
    pub trust: bool,
}
impl Layer {
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("name".into(), json!(self.name));
        if let Some(p) = self.preferred {
            m.insert("preferred".into(), json!(p));
        }
        m.insert("candles".into(), Value::Array(self.candles.clone()));
        if let Some(e) = &self.error {
            m.insert("error".into(), json!(e));
        }
        Value::Object(m)
    }
}
#[derive(Clone, Debug, Default)]
pub struct Merged {
    pub candles: Vec<Value>,
    pub sources: Vec<Value>,
}
/// A memoised `Merged` in compact form (see `Engine::memo`).
pub struct MemoSeries {
    candles: Box<str>,
    sources: Vec<Value>,
}
impl MemoSeries {
    fn of(m: &Merged) -> MemoSeries {
        MemoSeries { candles: serde_json::to_string(&m.candles).unwrap_or_else(|_| "[]".into()).into_boxed_str(), sources: m.sources.clone() }
    }
    /// None only if the text does not parse back (never expected): the caller then rebuilds the series.
    fn merged(&self) -> Option<Merged> {
        Some(Merged { candles: serde_json::from_str(&self.candles).ok()?, sources: self.sources.clone() })
    }
}
impl Merged {
    pub fn to_value(&self) -> Value {
        json!({"candles": self.candles, "sources": self.sources})
    }
}
fn close_of(c: &Value) -> f64 {
    js_number(c.get("closePrice"))
}
fn with_timestamp(c: &Value, ts: String) -> Value {
    let mut c = c.clone();
    if let Value::Object(m) = &mut c {
        m.insert("timestamp".into(), Value::String(ts));
        c
    } else {
        json!({"timestamp": ts})
    }
}

/// Upper median, as merge.cjs `median`.
fn median(a: &[f64]) -> f64 {
    let mut a = a.to_vec();
    a.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
    a[a.len() / 2]
}
/// merge.cjs `dividendSteps`: at most two steps between levels, nothing beyond 10 %.
fn dividend_steps(ratios: &[f64], max_diff: f64) -> bool {
    let (mut level, mut steps) = (ratios[0], 0);
    for &r in ratios {
        if !((r - 1.0).abs() <= 0.1) {
            return false;
        }
        if (r / level - 1.0).abs() >= max_diff {
            steps += 1;
            level = r;
        }
    }
    steps <= 2
}
/// merge.cjs `scaled`: the four prices times `f`, rounded to 6 decimals.
fn scaled(c: &Value, f: f64) -> Value {
    let mut c = c.clone();
    if let Value::Object(m) = &mut c {
        for k in ["openPrice", "highPrice", "lowPrice", "closePrice"] {
            if m.get(k).is_some_and(|v| !v.is_null()) {
                let v = (js_number(m.get(k)) * f * 1e6 + 0.5).floor() / 1e6;
                m.insert(k.into(), num(v));
            }
        }
    }
    c
}

/// `mergeDaily(layers, {market})` (maxDiff 0.5 %, minOverlap 3, window 20). US layers on another dividend scale are brought
/// to the result's scale (see merge.cjs).
pub fn merge_daily(layers: &[Layer], market: &str) -> Merged {
    let (max_diff, min_overlap, window) = (0.005, 3usize, 20usize);
    let keyed: Vec<(&Layer, BTreeMap<String, &Value>)> = layers
        .iter()
        .map(|l| {
            let mut rows = BTreeMap::new();
            for c in &l.candles {
                let ms = date_parse(c.get("timestamp"));
                if ms.is_finite() && close_of(c) > 0.0 {
                    if let Ok(d) = candle_day(&c["timestamp"], ms, market) {
                        rows.insert(d, c);
                    }
                }
            }
            (l, rows)
        })
        .collect();
    let most = keyed.iter().filter(|k| !k.0.fill_only).map(|k| k.1.len()).max().unwrap_or(0) as f64;
    let base_at = keyed.iter().position(|(l, r)| !l.fill_only && !r.is_empty() && (l.preferred == Some(true) || r.len() as f64 >= most / 2.0 || r.len() >= 300));
    let order: Vec<usize> = match base_at {
        Some(b) if b > 0 => std::iter::once(b).chain((0..keyed.len()).filter(|i| *i != b)).collect(),
        _ => (0..keyed.len()).collect(),
    };
    let mut merged: BTreeMap<String, Value> = BTreeMap::new();
    let mut sources = vec![];
    for i in order {
        let (layer, rows) = &keyed[i];
        let mut info = Map::new();
        info.insert("name".into(), json!(layer.name));
        info.insert("rows".into(), json!(rows.len()));
        info.insert("added".into(), json!(0));
        if rows.is_empty() {
            info.insert("status".into(), json!("empty"));
            sources.push(Value::Object(info));
            continue;
        }
        if merged.is_empty() {
            for (d, c) in rows {
                merged.insert(d.clone(), with_timestamp(c, canonical(d, market)));
            }
            info.insert("status".into(), json!("base"));
            info.insert("added".into(), json!(rows.len()));
            sources.push(Value::Object(info));
            continue;
        }
        let shared: Vec<&String> = rows.keys().filter(|d| merged.contains_key(*d)).collect();
        let overlap = &shared[shared.len().saturating_sub(window)..];
        let mut diff = 0.0f64;
        for d in overlap {
            let r = close_of(rows[*d]) / close_of(&merged[*d]);
            let x = if r.is_finite() { (r - 1.0).abs() } else { f64::INFINITY };
            diff = if x.is_nan() { diff } else { diff.max(x) };
        }
        info.insert("overlap".into(), json!(overlap.len()));
        if !overlap.is_empty() {
            info.insert("maxDiff".into(), num((diff * 1e5 + 0.5).floor() / 1e5));
        }
        // result / layer, one per shared day
        let ratios: Option<Vec<f64>> = (market == "US" && shared.len() >= min_overlap).then(|| shared.iter().map(|d| close_of(&merged[*d]) / close_of(rows[*d])).collect());
        let ok = if overlap.len() >= min_overlap {
            diff < max_diff || ratios.as_ref().is_some_and(|r| dividend_steps(&r[r.len().saturating_sub(window)..], max_diff))
        } else {
            layer.trust
        };
        if !ok {
            info.insert("status".into(), json!(if overlap.len() >= min_overlap { "rejected" } else { "no-overlap" }));
            sources.push(Value::Object(info));
            continue;
        }
        let (mut added, mut scaled_rows, mut at) = (0, 0, 0usize); // at = shared days before d
        for (d, c) in rows {
            if merged.contains_key(d) {
                at += 1;
                continue;
            }
            let mut row = with_timestamp(c, canonical(d, market));
            if let Some(r) = &ratios {
                let from = at.saturating_sub(2).min(r.len().saturating_sub(5));
                let f = median(&r[from..(from + 5).min(r.len())]);
                if (f - 1.0).abs() >= max_diff {
                    row = scaled(&row, f);
                    scaled_rows += 1;
                }
            }
            merged.insert(d.clone(), row);
            added += 1;
        }
        info.insert("added".into(), json!(added));
        if scaled_rows > 0 {
            info.insert("scaled".into(), json!(scaled_rows));
        }
        info.insert("status".into(), json!("merged"));
        sources.push(Value::Object(info));
    }
    Merged { candles: merged.into_values().collect(), sources }
}

/// Calendar gaps longer than `max_days` between consecutive candles, plus a stale tail (`gaps(candles, market, {since, until})`).
pub fn gaps(candles: &[Value], market: &str, since: f64, until: f64, max_days: f64) -> Result<Vec<(String, String)>, String> {
    let mut out = vec![];
    let mut prev: Option<f64> = None;
    for c in candles {
        let ms = date_parse(c.get("timestamp"));
        if ms < since {
            prev = Some(ms);
            continue;
        }
        if let Some(p) = prev {
            if ms - p > max_days * 86_400_000.0 {
                out.push((p, ms));
            }
        }
        prev = Some(ms);
    }
    if let Some(p) = prev {
        if until - p > max_days * 86_400_000.0 {
            out.push((p, until));
        }
    }
    out.into_iter().map(|(a, b)| Ok((day_key(a, market)?, day_key(b, market)?))).collect()
}

// ---------------------------------------------------------------------------------------------------------------
// rollup-daily.cjs

/// New York (date, minute of day) of a UTC second.
fn clock(t: f64) -> Option<(String, i64)> {
    let z = Timestamp::from_millisecond((t * 1000.0) as i64).ok()?.to_zoned(ny().clone());
    Some((format!("{:04}-{:02}-{:02}", z.year(), z.month(), z.day()), z.hour() as i64 * 60 + z.minute() as i64))
}
/// `sessionEnd`: from 2024 on; early closes by rule (`us_session_end`).
pub fn session_end(date: &str) -> Option<i64> {
    (date >= "2024-01-01").then(|| penny_core::history_store::us_session_end(date))
}
type Bar = Vec<f64>;
fn at(r: &[f64], i: usize) -> f64 {
    r.get(i).copied().unwrap_or(f64::NAN)
}
/// `localBars(store, symbol, months)`: [halves (30m), hours (1h)]; months None = the last 27.
pub async fn local_bars(store: &Store, symbol: &str, months: Option<&[String]>) -> Result<(Vec<Bar>, Vec<Bar>), String> {
    let key = store.roll_key(symbol, true);
    let idx = store.roll_index_read(&key);
    let empty = Map::new();
    let im = idx.get("months").and_then(|m| m.as_object()).unwrap_or(&empty);
    let mut all: Vec<&String> = im.keys().collect();
    all.sort();
    let pick: Vec<&String> = match months {
        Some(ms) => all.iter().filter(|m| ms.contains(m)).cloned().collect(),
        None => all[all.len().saturating_sub(27)..].to_vec(),
    };
    // insertion-ordered maps keyed by bucket open (later rows replace earlier ones)
    let (mut halves, mut hours): (Vec<Bar>, Vec<Bar>) = (vec![], vec![]);
    let (mut hi, mut ho): (HashMap<u64, usize>, HashMap<u64, usize>) = (HashMap::new(), HashMap::new());
    let put = |list: &mut Vec<Bar>, ix: &mut HashMap<u64, usize>, r: Bar| {
        let k = at(&r, 0).to_bits();
        match ix.get(&k) {
            Some(i) => list[*i] = r,
            None => {
                ix.insert(k, list.len());
                list.push(r);
            }
        }
    };
    for month in pick {
        let Some(data) = store.roll_month(&key, month, &im[month]).await? else { continue };
        let get = |n: &str| data.0.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_slice()).unwrap_or(&[]);
        for r in get("30m") {
            put(&mut halves, &mut hi, r.clone());
        }
        let mut quarters: Vec<&Bar> = vec![];
        let mut qi: HashMap<u64, usize> = HashMap::new();
        for r in get("15m") {
            let k = at(r, 0).to_bits();
            match qi.get(&k) {
                Some(i) => quarters[*i] = r,
                None => {
                    qi.insert(k, quarters.len());
                    quarters.push(r);
                }
            }
        }
        for a in &quarters {
            let t = at(a, 0);
            if t % 1800.0 == 0.0 {
                if let Some(bi) = qi.get(&(t + 900.0).to_bits()) {
                    let b = quarters[*bi];
                    put(&mut halves, &mut hi, vec![t, at(a, 1), js_max(at(a, 2), at(b, 2)), js_min(at(a, 3), at(b, 3)), at(b, 4), at(a, 5) + at(b, 5)]);
                }
            }
        }
        for r in get("1h") {
            put(&mut hours, &mut ho, r.clone());
        }
    }
    Ok((halves, hours))
}
fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}
/// `aggregateLocal(halves, hours)`: complete regular sessions from 30-minute bars, close-only days from the 16:00 hour.
pub fn aggregate_local(halves: &[Bar], hours: &[Bar]) -> Vec<Value> {
    let mut days: BTreeMap<String, HashMap<i64, &Bar>> = BTreeMap::new();
    for r in halves {
        let Some((date, minute)) = clock(at(r, 0)) else { continue };
        let Some(end) = session_end(&date) else { continue };
        if minute < 570 || minute >= end {
            continue;
        }
        days.entry(date).or_default().insert(minute, r);
    }
    let mut result: BTreeMap<String, Value> = BTreeMap::new();
    for (date, map) in &days {
        let end = session_end(date).unwrap_or(960);
        let rows: Vec<Option<&&Bar>> = (0..(end - 570) / 30).map(|i| map.get(&(570 + i * 30))).collect();
        if rows.iter().all(|r| r.is_some()) {
            let rows: Vec<&Bar> = rows.into_iter().map(|r| *r.unwrap()).collect();
            let high = rows.iter().fold(f64::NEG_INFINITY, |m, r| js_max(m, at(r, 2)));
            let low = rows.iter().fold(f64::INFINITY, |m, r| js_min(m, at(r, 3)));
            let vol = rows.iter().fold(0.0, |n, r| n + at(r, 5));
            result.insert(
                date.clone(),
                json!({"timestamp": format!("{date}T12:00:00Z"), "openPrice": num(at(rows[0], 1)), "highPrice": num(high), "lowPrice": num(low), "closePrice": num(at(rows[rows.len() - 1], 4)), "volume": num(vol), "localAggregate": "regular-30m"}),
            );
        }
    }
    for r in hours {
        let Some((date, minute)) = clock(at(r, 0)) else { continue };
        if let Some(end) = session_end(&date) {
            if minute == end - 60 && !result.contains_key(&date) {
                result.insert(date.clone(), json!({"timestamp": format!("{date}T12:00:00Z"), "closePrice": num(at(r, 4)), "localAggregate": "regular-close-only"}));
            }
        }
    }
    result.into_values().collect()
}
/// Rollup months ('YYYY-MM', UTC) touched by the given day ranges, one month of margin each side.
pub fn months_for(ranges: &[(String, String)]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for (a, b) in ranges {
        let (Some(y), Some(m)) = (a.get(0..4).and_then(|s| s.parse::<i64>().ok()), a.get(5..7).and_then(|s| s.parse::<i64>().ok())) else { continue };
        let mut k = y * 12 + (m - 1) - 1;
        let end = b.get(0..7).unwrap_or(b).to_string();
        for _ in 0..40 {
            let s = format!("{:04}-{:02}", k.div_euclid(12), k.rem_euclid(12) + 1);
            if !out.contains(&s) {
                out.push(s.clone());
            }
            if s > end {
                break;
            }
            k += 1;
        }
    }
    out
}
pub async fn rollup_daily(store: &Store, symbol: &str, months: Option<&[String]>) -> Result<Vec<Value>, String> {
    let (h, o) = local_bars(store, symbol, months).await?;
    Ok(aggregate_local(&h, &o))
}

// ---------------------------------------------------------------------------------------------------------------
// engine.cjs

pub struct Layers {
    pub layers: Vec<Layer>,
    pub stamp: String,
    /// `known(stamp)` was true: nothing was read
    pub hit: bool,
}

pub struct Engine {
    pub stores: Stores,
    me: Weak<Engine>,
    coverage: OnceLock<Arc<Coverage>>,
    /// `(memo key, stamp, series)`: the merged candles are kept as JSON text, not `Value` trees. 48 whole daily
    /// series as `serde_json::Value` objects held ~470 MB on a 16,700-series store (about 10x their JSON size);
    /// the text parses back to the same values (preserve_order + float_roundtrip).
    memo: Mutex<Vec<(String, String, Arc<MemoSeries>)>>,
}

static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();
/// The app's engine (`marketData(app)`); userData from the host (`PENNY_USER_DATA` / %APPDATA%\penny-chart-rust).
pub fn engine() -> Arc<Engine> {
    ENGINE.get_or_init(|| Engine::new(crate::ipc::user_data_dir())).clone()
}
/// Called by `register` with the host ctx's userData (first caller wins).
pub fn init(user_data: &Path) -> Arc<Engine> {
    ENGINE.get_or_init(|| Engine::new(user_data.to_path_buf())).clone()
}

fn obj_with(req: &Value, extra: &[(&str, Value)]) -> Value {
    let mut m = req.as_object().cloned().unwrap_or_default();
    for (k, v) in extra {
        m.insert(k.to_string(), v.clone());
    }
    Value::Object(m)
}

impl Engine {
    pub fn new(user_data: PathBuf) -> Arc<Engine> {
        Arc::new_cyclic(|me| Engine { stores: Stores::new(user_data), me: me.clone(), coverage: OnceLock::new(), memo: Mutex::new(vec![]) })
    }
    /// Stage 2: coverage records and gap-only requests (market_data_coverage.rs); built on first use.
    pub fn coverage(&self) -> Arc<Coverage> {
        self.coverage.get_or_init(|| Coverage::new(self.me.clone(), self.stores.user_data().join("market-data").join("coverage-v1.json"))).clone()
    }
    /// Stored candles. 1d (adjusted) = merged across stores; other intervals from the requesting mode's own store.
    pub async fn get_bars(&self, req: &Value, scope: Option<&str>) -> Result<Value, String> {
        let symbol = upper(req.get("symbol"));
        let interval = req.get("interval").filter(|v| truthy(v)).cloned().unwrap_or(json!("1d"));
        let adjusted = req.get("adjusted").filter(|v| !v.is_null()).cloned().unwrap_or(json!(true));
        if interval == "1d" && adjusted != Value::Bool(false) {
            let scope_v = scope.map(|s| json!(s));
            let mut r = obj_with(req, &[("symbol", json!(symbol))]);
            match scope_v {
                Some(s) => r["scope"] = s,
                None => {
                    if let Value::Object(m) = &mut r {
                        m.shift_remove("scope");
                    }
                }
            }
            return self.daily_merged(&r).await;
        }
        let store = match scope.filter(|s| !s.is_empty()) {
            Some(s) => self.stores.broker(s),
            None => self.stores.main(),
        };
        store.read(&obj_with(req, &[("symbol", json!(symbol)), ("interval", interval), ("adjusted", adjusted)])).await
    }
    pub async fn get_rollup(&self, req: &Value) -> Result<Value, String> {
        self.stores.main().read_rollup(req).await
    }
    /// `get_rollup` as JSON text, for the page channel.
    pub async fn get_rollup_text(&self, req: &Value) -> Result<String, String> {
        self.stores.main().read_rollup_text(req).await
    }
    /// Write path: same destinations as before, through one door.
    pub async fn write(&self, req: &Value, data: &Value, scope: Option<&str>) -> Result<Value, String> {
        let store = match scope.filter(|s| !s.is_empty()) {
            Some("yahoo") => self.stores.yahoo(),
            Some("alpaca") => self.stores.alpaca(),
            Some(s) => self.stores.broker(s),
            None => self.stores.main(),
        };
        store.merge(req, data).await
    }
    /// Whole daily series of every layer (`limit` default 50000). `known(stamp)`: the caller already holds the merge of
    /// exactly these files, nothing is read.
    pub async fn read_layers(&self, symbol: &str, scope: Option<&str>, limit: Option<Value>, known: Option<&(dyn Fn(&str) -> bool + Send + Sync)>) -> Result<Layers, String> {
        let key = key_for(&json!({"symbol": symbol, "interval": "1d", "adjusted": true}))?;
        let us = self.coverage().source_of(symbol);
        let defs = daily_layers(&self.stores, symbol, scope, &us).await?;
        let mut stamps = vec![];
        for l in &defs {
            stamps.push(self.stores.has_series(&l.dir, &key).await);
        }
        let mut parts: Vec<String> = defs.iter().zip(&stamps).map(|(l, s)| format!("{}={}", l.name, s.clone().unwrap_or_else(|| "null".into()))).collect();
        parts.sort();
        let stamp = parts.join("|");
        if known.is_some_and(|k| k(&stamp)) {
            return Ok(Layers { layers: vec![], stamp, hit: true });
        }
        let limit = limit.unwrap_or(json!(50000));
        let reads = defs.iter().zip(&stamps).map(|(l, s)| {
            let store = l.store(&self.stores);
            let (name, preferred, has, limit) = (l.name.clone(), l.preferred, s.is_some(), limit.clone());
            let symbol = symbol.to_string();
            async move {
                if !has {
                    return Layer { name, ..Default::default() };
                }
                match store.read(&json!({"symbol": symbol, "interval": "1d", "adjusted": true, "limit": limit})).await {
                    Ok(r) => Layer { name, preferred, candles: r["candles"].as_array().cloned().unwrap_or_default(), ..Default::default() },
                    Err(e) => Layer { name, error: Some(e), ..Default::default() },
                }
            }
        });
        let layers = futures_util::future::join_all(reads).await;
        Ok(Layers { layers, stamp, hit: false })
    }
    /// `dailyMerged({symbol, limit, before, scope, rollupFill=true})`
    pub async fn daily_merged(&self, req: &Value) -> Result<Value, String> {
        let symbol = upper(req.get("symbol"));
        let limit = js_number(req.get("limit"));
        let limit = if limit.is_nan() || limit == 0.0 { 24000.0 } else { limit }.max(1.0).min(50000.0);
        let scope = req.get("scope").filter(|v| truthy(v)).map(js_string);
        let rollup_fill = req.get("rollupFill").map_or(true, truthy);
        let result = self.merged_series(&symbol, scope.as_deref(), rollup_fill).await?;
        let end = match req.get("before") {
            Some(b) if truthy(b) => date_parse(Some(b)),
            _ => f64::INFINITY,
        };
        let candles: Vec<Value> = if end.is_finite() { result.candles.iter().filter(|c| date_parse(c.get("timestamp")) < end).cloned().collect() } else { result.candles.clone() };
        Ok(json!({"candles": slice_tail(&candles, limit), "source": "merged", "sources": result.sources}))
    }
    /// Merged whole series, memoised per symbol until a source file changes.
    pub async fn merged_series(&self, symbol: &str, scope: Option<&str>, rollup_fill: bool) -> Result<Merged, String> {
        let market = market_of(symbol);
        let roll_stamp: Option<String> = if market == "US" && rollup_fill { self.stores.has_series(&self.stores.main_dir(), &self.stores.main().roll_key(symbol, true)).await } else { Some(String::new()) };
        let tail = format!("|{}|{}", roll_stamp.clone().unwrap_or_else(|| "null".into()), day_key(now_ms(), market)?);
        let memo_key = format!("{}|{}|{}", symbol, scope.unwrap_or(""), rollup_fill);
        let hit = self.memo.lock().unwrap().iter().find(|m| m.0 == memo_key).map(|m| (m.1.clone(), m.2.clone()));
        let known = |s: &str| hit.as_ref().is_some_and(|h| h.0 == format!("{s}{tail}"));
        let mut layers = self.read_layers(symbol, scope, None, Some(&known)).await?;
        if layers.hit {
            if let Some(m) = hit.unwrap().1.merged() {
                return Ok(m);
            }
            layers = self.read_layers(symbol, scope, None, None).await?;
        }
        let stamp = format!("{}{}", layers.stamp, tail);
        let mut result = merge_daily(&layers.layers, market);
        if rollup_fill && market == "US" && !result.candles.is_empty() && roll_stamp.as_ref().is_some_and(|s| !s.is_empty()) {
            let end = now_ms();
            let horizon = end - ROLLUP_SPAN;
            let horizon_day = day_key(horizon, market)?;
            let holes: Vec<(String, String)> = gaps(&result.candles, market, horizon, end, 4.0)?.into_iter().map(|(a, b)| (if a < horizon_day { horizon_day.clone() } else { a }, b)).collect();
            if !holes.is_empty() {
                let fill = async {
                    let today = day_key(now_ms(), market)?;
                    let local: Vec<Value> = rollup_daily(&self.stores.main(), symbol, Some(&months_for(&holes)))
                        .await?
                        .into_iter()
                        .filter(|c| c["localAggregate"] == "regular-30m" && c["timestamp"].as_str().is_some_and(|t| t.get(..10).unwrap_or(t) < today.as_str()))
                        .collect();
                    Ok::<Vec<Value>, String>(local)
                };
                if let Ok(local) = fill.await {
                    if !local.is_empty() {
                        let base = result.sources.iter().find(|s| s["status"] == "base").and_then(|s| s["name"].as_str()).map(String::from);
                        let mut all = layers.layers.clone();
                        all.push(Layer { name: "rollup".into(), fill_only: true, candles: local, trust: base.as_deref() == Some("main"), ..Default::default() });
                        result = merge_daily(&all, market);
                    }
                }
            }
        }
        let mut memo = self.memo.lock().unwrap();
        memo.retain(|m| m.0 != memo_key);
        memo.push((memo_key, stamp, Arc::new(MemoSeries::of(&result))));
        while memo.len() > 48 {
            memo.remove(0);
        }
        Ok(result)
    }
    /// Newest stored daily bars only (symbol search trading value / market cap): the tail of each layer, no rollup fill.
    pub async fn latest_daily(&self, symbol: &str, limit: f64) -> Result<Vec<Value>, String> {
        let symbol = symbol.to_uppercase();
        let layers = self.read_layers(&symbol, None, Some(num(limit)), None).await?;
        Ok(slice_tail(&merge_daily(&layers.layers, market_of(&symbol)).candles, limit))
    }
    /// Market Compass / judgment read `getDaily({symbol, limit=360, referenceDates=[]})`.
    pub async fn get_daily(&self, req: &Value) -> Result<Value, String> {
        let symbol = upper(req.get("symbol"));
        let limit = match req.get("limit") {
            None => 360.0,
            l => js_number(l),
        };
        let limit = if limit.is_nan() || limit == 0.0 { 360.0 } else { limit }.min(2000.0).max(1.0);
        let reference: Vec<Value> = req.get("referenceDates").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let market = market_of(&symbol);
        let layers = self.read_layers(&symbol, None, Some(num(limit + 120.0)), None).await?;
        let mut result = merge_daily(&layers.layers, market);
        let daily = result.candles.clone();
        let base = result.sources.iter().find(|s| s["status"] == "base").and_then(|s| s["name"].as_str()).unwrap_or("").to_string();
        let now = now_ms();
        let today = utc_day(now);
        let floor = now - 600.0 * 86_400_000.0;
        let ts = |c: &Value| c["timestamp"].as_str().unwrap_or("").to_string();
        let latest = daily.last().map(|c| ts(c).chars().take(10).collect::<String>()).unwrap_or_default();
        let recent: Vec<&Value> = daily.iter().filter(|c| date_parse(c.get("timestamp")) >= floor).collect();
        let daily_dates: HashSet<String> = recent.iter().map(|c| ts(c).chars().take(10).collect()).collect();
        let mut prev = parse_date(&format!("{today}T12:00:00Z"));
        loop {
            prev -= 86_400_000.0;
            let dow = ((prev / 86_400_000.0).floor() as i64 + 4).rem_euclid(7);
            if dow != 0 && dow != 6 {
                break;
            }
        }
        let previous = utc_day(prev);
        let fast_daily = recent.len() as f64 >= 300f64.min(limit)
            && latest >= previous
            && if !reference.is_empty() {
                reference.iter().all(|d| d.as_str().is_some_and(|d| daily_dates.contains(d)))
            } else {
                recent.windows(2).all(|w| date_parse(w[1].get("timestamp")) - date_parse(w[0].get("timestamp")) <= 4.0 * 86_400_000.0)
            };
        let (mut aggregated, mut close_only) = (0, 0);
        if market == "US" && !fast_daily {
            if let Ok(local) = rollup_daily(&self.stores.main(), &symbol, None).await {
                let local: Vec<Value> = local.into_iter().filter(|c| { let x = ts(c); x.get(..10).unwrap_or(&x) < today.as_str() }).collect();
                if !local.is_empty() {
                    let had: HashSet<String> = daily.iter().map(|c| ts(c).chars().take(10).collect()).collect();
                    let mut all = layers.layers.clone();
                    all.push(Layer { name: "rollup".into(), fill_only: true, candles: local, trust: base == "main" || daily.is_empty(), ..Default::default() });
                    result = merge_daily(&all, market);
                    for c in &result.candles {
                        if let Some(a) = c.get("localAggregate").filter(|a| truthy(a)) {
                            if !had.contains(&ts(c).chars().take(10).collect::<String>()) {
                                if a == "regular-close-only" {
                                    close_only += 1;
                                } else {
                                    aggregated += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        let scope = if base == "alpaca" {
            "alpaca-daily"
        } else if base == "yahoo" {
            "yahoo-daily"
        } else if base.starts_with("broker:") {
            "broker-history"
        } else {
            "chart-history"
        };
        Ok(json!({"candles": slice_tail(&result.candles, limit), "source": "local", "local": {"daily": daily.len(), "aggregated": aggregated, "closeOnly": close_only, "scope": scope, "latest": latest, "fastDaily": fast_daily, "sources": result.sources}}))
    }
    pub async fn ensure(&self, req: Value, opts: Option<EnsureOpts>) -> Result<Value, ApiErr> {
        self.coverage().ensure(req, opts, false).await
    }
    /// Folders whose daily/rollup files decide a symbol's merged result (for caches keyed on file stamps).
    pub async fn source_dirs(&self) -> Vec<PathBuf> {
        let scopes = self.stores.broker_scopes().await;
        let mut v = vec![self.stores.main_dir(), self.stores.alpaca_dir(), self.stores.yahoo_dir()];
        v.extend(scopes.iter().map(|s| self.stores.broker_dir(s)));
        v
    }
}

// ---------------------------------------------------------------------------------------------------------------
// wiring + test channels

pub fn register(r: &mut crate::ipc::Router, ctx: &Arc<crate::ipc::Ctx>) {
    init(&ctx.user_data);
    // toss-backend.cjs wires the trend rank and the breadth count to the engine (lines ~621-622). Contract tests of those
    // modules feed them from PENNY_TEST_DAILY_DIR instead, so the engine reader is not installed then.
    if std::env::var_os("PENNY_TEST_DAILY_DIR").filter(|s| !s.is_empty()).is_none() {
        super::breadth_universe::set_read_daily(Arc::new(|symbol: String, limit: usize| Box::pin(async move { engine().latest_daily(&symbol, limit as f64).await.map(Value::Array) })));
        super::sctr_universe::set_read_daily(Arc::new(|symbol: String, limit: usize| Box::pin(async move { engine().get_daily(&json!({"symbol": symbol, "limit": limit})).await })));
    }
    if !super::ui_common::harness(ctx) {
        return;
    }
    test_channels(r);
}

/// `__test:hubmd:*` (harness only). Each request names its userData folder; engines are kept per folder.
fn test_channels(r: &mut crate::ipc::Router) {
    use super::market_common::arg;
    static ENGINES: OnceLock<Mutex<HashMap<String, Arc<Engine>>>> = OnceLock::new();
    fn eng(ud: &str) -> Arc<Engine> {
        ENGINES.get_or_init(Default::default).lock().unwrap().entry(ud.to_string()).or_insert_with(|| Engine::new(PathBuf::from(ud))).clone()
    }
    r.handle("__test:hubmd:engine", |c| async move {
        let ud = js_string(&arg(&c, 0));
        let op = js_string(&arg(&c, 1));
        let a = arg(&c, 2);
        let e = eng(&ud);
        let s = |v: &Value| v.as_str().map(String::from);
        let res = match op.as_str() {
            "getBars" => e.get_bars(&a[0], s(&a[1]).as_deref()).await,
            "getRollup" => e.get_rollup(&a[0]).await,
            "write" => e.write(&a[0], &a[1], s(&a[2]).as_deref()).await,
            "dailyMerged" => e.daily_merged(&a[0]).await,
            "mergedSeries" => e.merged_series(&js_string(&a[0]), s(&a[1]).as_deref(), a[2].as_bool().unwrap_or(true)).await.map(|m| m.to_value()),
            "latestDaily" => e.latest_daily(&js_string(&a[0]), a[1].as_f64().unwrap_or(3.0)).await.map(Value::Array),
            "getDaily" => e.get_daily(&a[0]).await,
            "readLayers" => e.read_layers(&js_string(&a[0]), s(&a[1]).as_deref(), a.get(2).filter(|v| !v.is_null()).cloned(), None).await.map(|l| json!({"layers": l.layers.iter().map(Layer::to_value).collect::<Vec<_>>(), "stamp": l.stamp})),
            "sourceDirs" => Ok(json!(e.source_dirs().await.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>())),
            "brokerScopes" => Ok(json!(e.stores.broker_scopes().await)),
            "rollupDaily" => {
                let months: Option<Vec<String>> = a[1].as_array().map(|x| x.iter().map(js_string).collect());
                rollup_daily(&e.stores.main(), &js_string(&a[0]), months.as_deref()).await.map(Value::Array)
            }
            "sessionEnd" => Ok(json!(session_end(&js_string(&a[0])))),
            "monthsFor" => {
                let r: Vec<(String, String)> = a[0].as_array().map(|x| x.iter().map(|p| (js_string(&p[0]), js_string(&p[1]))).collect()).unwrap_or_default();
                Ok(json!(months_for(&r)))
            }
            "mergeDaily" => {
                let layers: Vec<Layer> = a[0]
                    .as_array()
                    .map(|x| {
                        x.iter()
                            .map(|l| Layer { name: js_string(&l["name"]), preferred: l["preferred"].as_bool(), candles: l["candles"].as_array().cloned().unwrap_or_default(), fill_only: truthy(&l["fillOnly"]), trust: truthy(&l["trust"]), error: None })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(merge_daily(&layers, a[1].as_str().unwrap_or("US")).to_value())
            }
            "store" => {
                let st = match s(&a[0]).as_deref() {
                    Some("main") | None => e.stores.main(),
                    Some("alpaca") => e.stores.alpaca(),
                    Some("yahoo") => e.stores.yahoo(),
                    Some(x) => e.stores.broker(x),
                };
                let rest: Vec<Value> = a.as_array().and_then(|v| v.get(2..)).map(|x| x.to_vec()).unwrap_or_default();
                super::history_store::test_op(&st, &js_string(&a[1]), &rest).await
            }
            "ensure" | "plan" | "snapshot" | "log" => super::market_data_coverage::test_op(&e, &op, &a).await,
            _ => Err(format!("unknown op {op}")),
        };
        // `undefined` results (flushRollups) stay undefined instead of being escaped by `wrap`
        Ok(match res {
            Ok(v) if crate::ipc::is_undef(&v) => json!({"ok": true, "data": v}),
            r => super::market_common::envelope(r),
        })
    });
}
