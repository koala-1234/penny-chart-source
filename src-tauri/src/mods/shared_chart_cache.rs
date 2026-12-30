//! Port of `shared-chart-cache.cjs`: the in-memory, LAN-shared chart cache (`SharedChartCache`). No IPC channels
//! of its own and no files: the later Rust port of lan-sync.cjs calls `validate`, `put`, `get`.
//! Same limits as the JS: 5000 bars per entry, 256 entries / 32 MiB (by `JSON.stringify(bars)` byte length, JS number
//! text) with oldest-first eviction, 15 s freshness, insertion order (a re-put moves the key to the end).
//! The clock is injected like the JS `{now}` option (default: wall clock in ms).
//! Error texts are the JS ones ('Invalid chart request' / 'Invalid chart data' / 'Invalid candle', not localized),
//! plus the V8 TypeError text when a bar is null.
#![allow(dead_code)] // pub API for the later lan-sync.cjs port
use crate::ipc::{Ctx, Router};
use penny_core::app_preferences::jsjson as js;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const SOURCES: [&str; 4] = ["toss", "alpaca", "upbit", "binance"];
const INTERVALS: [&str; 8] = ["1m", "5m", "15m", "1h", "4h", "1d", "1w", "1M"];
const FIELDS: [&str; 6] = ["time", "open", "high", "low", "close", "volume"];
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 256;

pub type Clock = Box<dyn Fn() -> f64 + Send + Sync>;

struct Entry {
    bars: Vec<Value>,
    source: String,
    device: Value,
    at: f64,
    bytes: usize,
}

pub struct SharedChartCache {
    now: Clock,
    /// insertion order, like the JS Map
    entries: Vec<(String, Entry)>,
    bytes: usize,
}

fn wall_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

/// `String(v)` with `None` = undefined (the JS builds the key and tests the symbol with string coercion).
fn str_of(v: Option<&Value>) -> String {
    v.map(js::to_js_string).unwrap_or_else(|| "undefined".into())
}

/// `/^[A-Za-z0-9._-]{1,40}$/`
fn symbol_ok(s: &str) -> bool {
    (1..=40).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn is_in(v: Option<&Value>, list: &[&str]) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| list.contains(&s))
}

/// `b[k]` for a bar: null/undefined bar is the V8 TypeError; strings/arrays/numbers have no such fields.
fn field(b: &Value, k: &str) -> Result<Option<f64>, String> {
    match b {
        Value::Null => Err(format!("Cannot read properties of null (reading '{k}')")),
        Value::Object(m) => Ok(m.get(k).and_then(Value::as_f64)),
        _ => Ok(None),
    }
}

impl Default for SharedChartCache {
    fn default() -> Self {
        Self::new(None)
    }
}

impl SharedChartCache {
    /// `new SharedChartCache({now})`; `None` = `Date.now`.
    pub fn new(now: Option<Clock>) -> Self {
        Self { now: now.unwrap_or_else(|| Box::new(wall_ms)), entries: Vec::new(), bytes: 0 }
    }

    pub fn total_bytes(&self) -> usize {
        self.bytes
    }

    pub fn keys(&self) -> Vec<String> {
        self.entries.iter().map(|(k, _)| k.clone()).collect()
    }

    fn remove(&mut self, key: &str) {
        if let Some(i) = self.entries.iter().position(|(k, _)| k == key) {
            let (_, e) = self.entries.remove(i);
            self.bytes -= e.bytes;
        }
    }

    pub fn validate(&self, p: &Value) -> Result<(), String> {
        let bad = !js::truthy(Some(p))
            || !symbol_ok(&str_of(js::get(p, "symbol")))
            || !is_in(js::get(p, "interval"), &INTERVALS)
            || (js::truthy(js::get(p, "source")) && !is_in(js::get(p, "source"), &SOURCES));
        if bad {
            return Err("Invalid chart request".into());
        }
        Ok(())
    }

    /// `put(p, device)`: store a feed's bars (replacing the same source/symbol/interval).
    pub fn put(&mut self, p: &Value, device: Value) -> Result<(), String> {
        self.validate(p)?;
        let bars_in = match js::get(p, "bars") {
            Some(Value::Array(a)) if is_in(js::get(p, "source"), &SOURCES) && !js::truthy(js::get(p, "mock")) && !a.is_empty() && a.len() <= 5000 => a,
            _ => return Err("Invalid chart data".into()),
        };
        let limit = (self.now)() / 1000.0 + 86400.0;
        let mut previous = 0.0;
        let mut bars = Vec::with_capacity(bars_in.len());
        for b in bars_in {
            let mut v = [0.0; 6];
            let mut ok = true;
            for (i, k) in FIELDS.iter().enumerate() {
                match field(b, k)? {
                    Some(x) if x.is_finite() => v[i] = x,
                    _ => ok = false,
                }
            }
            let [time, open, high, low, close, volume] = v;
            if !ok || time <= previous || time > limit || time < 0.0 || low > open.min(close) || high < open.max(close) || volume < 0.0 {
                return Err("Invalid candle".into());
            }
            previous = time;
            let out: Map<String, Value> = FIELDS.iter().zip(v).map(|(k, x)| (k.to_string(), js::num(x))).collect();
            bars.push(Value::Object(out));
        }
        let bars_v = Value::Array(bars);
        let bytes = js::stringify_len(&bars_v);
        let Value::Array(bars) = bars_v else { unreachable!() };
        let source = js::get(p, "source").and_then(Value::as_str).unwrap_or_default().to_string();
        let key = format!("{source}:{}:{}", str_of(js::get(p, "symbol")), str_of(js::get(p, "interval")));
        self.remove(&key);
        let at = (self.now)();
        self.entries.push((key, Entry { bars, source, device, at, bytes }));
        self.bytes += bytes;
        while self.bytes > MAX_BYTES || self.entries.len() > MAX_ENTRIES {
            let (_, e) = self.entries.remove(0);
            self.bytes -= e.bytes;
        }
        Ok(())
    }

    /// `get(p)`: fresh (15 s) bars with at least `count` candles, `None` when nothing fits.
    pub fn get(&mut self, p: &Value) -> Result<Option<Value>, String> {
        self.validate(p)?;
        let c = js::to_number(js::get(p, "count"));
        let c = if c != 0.0 && !c.is_nan() { c } else { 600.0 };
        let count = c.floor().max(1.0).min(5000.0) as usize;
        let sources: Vec<String> = if js::truthy(js::get(p, "source")) {
            vec![str_of(js::get(p, "source"))]
        } else {
            SOURCES.iter().map(|s| s.to_string()).collect()
        };
        let tail = format!(":{}:{}", str_of(js::get(p, "symbol")), str_of(js::get(p, "interval")));
        for source in sources {
            let key = format!("{source}{tail}");
            let Some((at, len)) = self.entries.iter().find(|(k, _)| *k == key).map(|(_, e)| (e.at, e.bars.len())) else { continue };
            if (self.now)() - at > 15000.0 {
                self.remove(&key);
                continue;
            }
            if len < count {
                continue;
            }
            let e = &self.entries.iter().find(|(k, _)| *k == key).unwrap().1;
            let bars = Value::Array(e.bars[len - count..].to_vec());
            let age = (self.now)() - at;
            return Ok(Some(json!({"bars": bars, "source": source, "mock": false, "stored": true, "via": "LAN", "ageMs": js::num(age)})));
        }
        Ok(None)
    }

    /// The device id stored with an entry (the JS keeps it but never reads it back).
    pub fn device_of(&self, key: &str) -> Option<&Value> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, e)| &e.device)
    }

    pub fn source_of(&self, key: &str) -> Option<&str> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, e)| e.source.as_str())
    }
}

// ---- contract harness only (PENNY_S10_TEST=1, no app): compared with shared-chart-cache.cjs ----

static TEST_NOW: Mutex<f64> = Mutex::new(0.0);
static TEST: Mutex<Option<HashMap<String, SharedChartCache>>> = Mutex::new(None);

fn test_arg(args: &Value, i: usize) -> Option<Value> {
    let v = args.get(i)?;
    if crate::ipc::is_undef(v) {
        None
    } else {
        Some(crate::ipc::unwrap(v.clone()))
    }
}

fn test_op(op: &str, args: &Value) -> Result<Value, String> {
    let a = |i| test_arg(args, i);
    let name = a(0).as_ref().map(js::to_js_string).unwrap_or_default();
    let mut g = TEST.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    let p = a(1).unwrap_or(Value::Null);
    Ok(match op {
        "new" => {
            map.insert(name.clone(), SharedChartCache::new(Some(Box::new(|| *TEST_NOW.lock().unwrap()))));
            Value::Null
        }
        "setNow" => {
            *TEST_NOW.lock().unwrap() = a(0).as_ref().and_then(Value::as_f64).unwrap_or(0.0);
            Value::Null
        }
        "validate" => {
            map.get(&name).ok_or("no instance")?.validate(&p)?;
            Value::Null
        }
        "put" => {
            let c = map.get_mut(&name).ok_or("no instance")?;
            c.put(&p, a(2).unwrap_or(Value::Null))?;
            Value::Null
        }
        "get" => map.get_mut(&name).ok_or("no instance")?.get(&p)?.unwrap_or(Value::Null),
        "state" => {
            let c = map.get(&name).ok_or("no instance")?;
            json!({"bytes": c.total_bytes(), "keys": c.keys(), "devices": c.keys().iter().map(|k| c.device_of(k).cloned().unwrap_or(Value::Null)).collect::<Vec<_>>()})
        }
        _ => return Err(format!("unknown op {op}")),
    })
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    if ctx.app.is_some() || std::env::var("PENNY_S10_TEST").as_deref() != Ok("1") {
        return;
    }
    r.handle("__test:hubsmall:cache", |c| async move {
        let op = c.arg(0).as_str().unwrap_or("").to_string();
        let args = c.args.get(1).cloned().unwrap_or(Value::Null);
        Ok(match test_op(&op, &args) {
            Ok(v) => json!({"ok": true, "value": crate::ipc::wrap(v)}),
            Err(m) => json!({"ok": false, "error": m}),
        })
    });
}
