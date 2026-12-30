//! Shared helpers of the 10.3 "data hub" batch (toss-backend, history-download and the download workers).
//! JS Date.parse / toISOString subsets (from rust-core `stage2_util.rs`), JS-number JSON values, the error type the
//! JS modules throw (`Error` with `status` / `fatal` / `tokenReplaced` / `payload`), and `undefined` inside state objects.
#![allow(dead_code)]
use serde_json::{Map, Value};
use std::future::Future;
use std::pin::Pin;

#[path = "../../../rust-core/src/stage2_util.rs"]
mod s2;

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Date.parse (ISO shapes the app writes; NaN otherwise)
pub fn parse_date(s: &str) -> f64 {
    s2::parse_date(s)
}
/// Date.parse of a JS value: strings parse, anything else is NaN (Date.parse(null) = NaN).
pub fn parse_v(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::String(s)) => parse_date(s),
        _ => f64::NAN,
    }
}
/// new Date(ms).toISOString(); empty string where JS throws (callers avoid that case).
pub fn iso(ms: f64) -> String {
    s2::iso(ms).unwrap_or_default()
}
pub fn iso_opt(ms: f64) -> Option<String> {
    s2::iso(ms)
}
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    s2::days_from_civil(y, m, d)
}
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    s2::civil_from_days(z)
}

pub fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

/// JS number as a JSON value: integral values become integers so they print like JS.
pub fn num(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        Value::from(f as i64)
    } else {
        serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
    }
}
/// Number(x) of a JSON value (undefined/missing -> NaN, null -> 0, bool -> 0/1, numeric strings)
pub fn to_num(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => *b as i32 as f64,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                // Rust also accepts "inf"/"nan" (JS: NaN); JS-only shapes (0x.., Infinity) do not occur in these fields
                let lower = t.to_ascii_lowercase();
                if lower.contains("inf") || lower.contains("nan") { f64::NAN } else { t.parse::<f64>().unwrap_or(f64::NAN) }
            }
        }
        Some(v) if crate::ipc::is_undef(v) => f64::NAN,
        _ => f64::NAN,
    }
}
/// `x || 0` for numeric fields
pub fn num_or0(v: Option<&Value>) -> f64 {
    match v.and_then(|v| v.as_f64()) {
        Some(f) if f != 0.0 && !f.is_nan() => f,
        _ => 0.0,
    }
}
/// JS truthiness of a JSON value (undefined markers are falsy).
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(v) => !crate::ipc::is_undef(v),
    }
}
/// a JS value is `undefined` (missing or the codec marker)
pub fn is_undef(v: Option<&Value>) -> bool {
    match v {
        None => true,
        Some(v) => crate::ipc::is_undef(v),
    }
}
/// `x ?? fallback`
pub fn nullish(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null)) || v.is_some_and(crate::ipc::is_undef)
}
/// JS strict equality of two JSON values (numbers by value).
pub fn js_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (None, Some(x)) | (Some(x), None) => crate::ipc::is_undef(x),
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        (Some(x), Some(y)) => {
            if crate::ipc::is_undef(x) || crate::ipc::is_undef(y) {
                return crate::ipc::is_undef(x) && crate::ipc::is_undef(y);
            }
            match (x, y) {
                (Value::Object(_), _) | (Value::Array(_), _) => false,
                _ => x == y,
            }
        }
    }
}
/// `obj[key] = undefined` keeps the key's position (JSON.stringify drops it, structured clone keeps it).
pub fn set_undef(m: &mut Map<String, Value>, key: &str) {
    m.insert(key.into(), crate::ipc::undef());
}
/// Value for a file: drop `undefined` members like JSON.stringify does (recursively; array items become null).
pub fn strip_undef(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(o.iter().filter(|(_, x)| !crate::ipc::is_undef(x)).map(|(k, x)| (k.clone(), strip_undef(x))).collect()),
        Value::Array(a) => Value::Array(a.iter().map(|x| if crate::ipc::is_undef(x) { Value::Null } else { strip_undef(x) }).collect()),
        x => x.clone(),
    }
}

/// The HistoryStore calls the download workers make (alpaca-history, yahoo-daily, range-download, coverage warm-up).
/// Implemented over `history_store::Store` by `hub_store.rs`; contract tests plug in fakes. Requests/results are the JS shapes.
pub trait CandleStore: Send + Sync {
    fn dir(&self) -> std::path::PathBuf;
    fn forget(&self, key: &str);
    fn read(&self, req: Value) -> BoxFut<Result<Value, ApiErr>>;
    fn merge(&self, req: Value, data: Value) -> BoxFut<Result<Value, ApiErr>>;
    /// mergeRollupBars({symbol, interval, adjusted, writer}, rows)
    fn merge_rollup_bars(&self, req: Value, rows: Value) -> BoxFut<Result<Value, ApiErr>>;
    fn writer_edge(&self, symbol: &str, writer: &str, interval: &str) -> BoxFut<Result<Option<f64>, ApiErr>>;
    /// readRollup({symbol, interval, limit}) -> rows `[[time, o, h, l, c, v], ...]`
    fn read_rollup(&self, req: Value) -> BoxFut<Result<Value, ApiErr>>;
    fn roll_index(&self, key: &str) -> BoxFut<Result<Value, ApiErr>>;
    fn roll_key(&self, symbol: &str) -> String;
    /// addPin({symbol, kind, from, to})
    fn add_pin(&self, req: Value) -> BoxFut<Result<Value, ApiErr>>;
    fn flush_rollups(&self) -> BoxFut<Result<(), ApiErr>>;
    /// compactMinutes({symbols})
    fn compact_minutes(&self, symbols: Vec<String>) -> BoxFut<Result<Value, ApiErr>>;
    /// `store.minuteHolds.add/delete(symbol)`
    fn hold_minutes(&self, symbol: &str, on: bool);
    /// `store.minuteLease.set(symbol, until)` / `.delete(symbol)` (None)
    fn lease_minutes(&self, symbol: &str, until: Option<f64>);
}

/// history-store keyFor({symbol, interval, adjusted}) (error text = the localized "check" message)
pub fn key_for(symbol: &str, interval: &str, adjusted: bool) -> Result<String, String> {
    let code = symbol.to_uppercase();
    let ok = !code.is_empty() && code.chars().count() <= 20 && code.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase() || c == b'.' || c == b'-');
    if !ok || !matches!(interval, "1m" | "1d") {
        return Err(super::main_locale::t("en103.main.histstore.check", &[]));
    }
    Ok(format!("{code}--{interval}--{}", if adjusted { "adjusted" } else { "original" }))
}

/// Options of `ensure(req, {cancelled, onPage, onRequest})` (market-data coverage) as the download workers pass them.
#[derive(Clone)]
pub struct EnsureOpts {
    pub cancelled: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    /// onPage({rows})
    pub on_page: Option<std::sync::Arc<dyn Fn(f64) + Send + Sync>>,
    pub on_request: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

/// Value for IPC: the codec (structured-clone subset) drops `undefined` object members like JSON; array items stay undefined.
pub fn for_ipc(v: Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(o.into_iter().filter(|(_, x)| !crate::ipc::is_undef(x)).map(|(k, x)| (k, for_ipc(x))).collect()),
        Value::Array(a) => Value::Array(a.into_iter().map(|x| if crate::ipc::is_undef(&x) { x } else { for_ipc(x) }).collect()),
        x => x,
    }
}

/// An `Error` as the JS modules throw it: message plus the fields callers test.
#[derive(Clone, Debug, Default)]
pub struct ApiErr {
    pub message: String,
    pub status: f64,
    pub fatal: bool,
    pub token_replaced: bool,
    pub payload: Value,
}
impl ApiErr {
    pub fn new(message: impl Into<String>) -> ApiErr {
        ApiErr { message: message.into(), ..Default::default() }
    }
    pub fn status(message: impl Into<String>, status: f64) -> ApiErr {
        ApiErr { message: message.into(), status, ..Default::default() }
    }
    pub fn fatal(message: impl Into<String>) -> ApiErr {
        ApiErr { message: message.into(), fatal: true, ..Default::default() }
    }
}
impl From<String> for ApiErr {
    fn from(s: String) -> Self {
        ApiErr::new(s)
    }
}
impl From<&str> for ApiErr {
    fn from(s: &str) -> Self {
        ApiErr::new(s)
    }
}

/// Atomic write like `fs.writeFileSync(tmp)` + fsync + rename.
/// Writers are serialized: JS writes synchronously, so two saves (a coalesced timer and an explicit save) never share the .tmp file.
/// Progress files hold every symbol in one JSON and used to be rewritten whole for each one (gigabytes during a first
/// download). `soon` writes at once when the last write is `every` or longer ago, else once when that time is over.
pub struct SaveGate {
    last: std::sync::Mutex<Option<std::time::Instant>>,
    armed: std::sync::atomic::AtomicBool,
    every: std::time::Duration,
}
impl SaveGate {
    pub const fn new(every: std::time::Duration) -> SaveGate {
        SaveGate { last: std::sync::Mutex::new(None), armed: std::sync::atomic::AtomicBool::new(false), every }
    }
    /// A write happens now, whoever asked for it.
    pub fn wrote(&self) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    }
    /// None: write now. Some(None): a later write is already planned. Some(Some(d)): the caller plans one in `d` and calls `fired` then.
    pub fn later(&self) -> Option<Option<std::time::Duration>> {
        let left = self.last.lock().unwrap_or_else(|e| e.into_inner()).and_then(|t| self.every.checked_sub(t.elapsed())).filter(|d| !d.is_zero())?;
        Some((!self.armed.swap(true, std::sync::atomic::Ordering::SeqCst)).then_some(left))
    }
    pub fn fired(&self) {
        self.armed.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    /// A planned write has not happened yet.
    pub fn pending(&self) -> bool {
        self.armed.load(std::sync::atomic::Ordering::SeqCst)
    }
}
#[cfg(test)]
mod save_gate_tests {
    use super::SaveGate;
    use std::time::Duration;
    #[test]
    fn writes_once_per_period() {
        let g = SaveGate::new(Duration::from_millis(60));
        assert_eq!(g.later(), None);
        g.wrote();
        assert!(matches!(g.later(), Some(Some(_))));
        assert_eq!(g.later(), Some(None));
        assert!(g.pending());
        g.fired();
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(g.later(), None);
    }
}

pub fn write_atomic(file: &std::path::Path, text: &str, fsync: bool) -> std::io::Result<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    penny_core::user_json::before_replace(file)?;
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut tmp = file.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        if fsync {
            f.sync_all()?;
        }
    }
    std::fs::rename(&tmp, file)
}
