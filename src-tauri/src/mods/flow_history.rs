//! Port of `flow-history.cjs`: the 수급 alert history (`flow-history.json` in userData, newest first, at most
//! `LIMIT` rows). No IPC channels of its own: the later Rust port of background.cjs owns `flow:history` and the
//! flow-alert path and calls `FlowHistory::{open, list, append}` / `flow_record`.
//! Same file bytes as the JS (`JSON.stringify(rows)` with JS number text and key order via penny_core jsjson,
//! written to `<file>.tmp` then renamed).
//! Differences (documented):
//! - `now`: `None` is `undefined` (then `Date.now()`); any other value is stored as given in `receivedAt`, like the JS.
//! - fs / JSON.parse error texts are Rust's (the JS shows Node's / V8's); the format error is the same localized text.
//! - String limits (`.slice(0,n)`) count UTF-16 units; a cut through a surrogate pair drops the half (JS would keep a
//!   lone surrogate, which a Rust string cannot hold).
//! - A stored number beyond f64 range is a parse error here (JSON.parse would read Infinity).
#![allow(dead_code)] // pub API for the later background.cjs port
use super::main_locale::l;
use crate::ipc::{Ctx, Router};
use crate::jsutil::slice16;
use penny_core::app_preferences::jsjson as js;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const LIMIT: usize = 1000;

fn now_ms() -> Value {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    json!(ms)
}

/// `String(v)` with `None` = undefined.
fn str_of(v: Option<&Value>) -> String {
    v.map(js::to_js_string).unwrap_or_else(|| "undefined".into())
}

/// `String(v||fallback)`
fn str_or(v: Option<&Value>, fallback: impl FnOnce() -> String) -> String {
    if js::truthy(v) {
        str_of(v)
    } else {
        fallback()
    }
}

/// `n(v)`: `Number(v)` when finite, else null (so `null` gives 0, missing gives null, like the JS).
fn n(v: Option<&Value>) -> Value {
    let x = js::to_number(v);
    if x.is_finite() {
        js::num(x)
    } else {
        Value::Null
    }
}

/// `flowRecord(p, now)`: the history row for a flow alert payload, `Ok(None)` when it is not a flow alert.
/// `p` `None` is undefined; reading from null/undefined fails with the V8 TypeError text.
pub fn flow_record(p: Option<&Value>, now: Option<Value>) -> Result<Option<Value>, String> {
    let p = match p {
        None => return Err("Cannot read properties of undefined (reading 'interval')".into()),
        Some(Value::Null) => return Err("Cannot read properties of null (reading 'interval')".into()),
        Some(p) => p,
    };
    let get = |k: &str| js::get(p, k);
    if get("interval").and_then(Value::as_str) != Some("flow") || !js::truthy(get("symbol")) {
        return Ok(None);
    }
    let now = now.unwrap_or_else(now_ms);
    let flow = match get("flow") {
        Some(f @ (Value::Object(_) | Value::Array(_))) => f.clone(),
        _ => Value::Null,
    };
    let id = if js::truthy(get("historyId")) {
        str_of(get("historyId"))
    } else {
        let fp = if js::truthy(get("fingerprint")) { get("fingerprint") } else { get("time") };
        let key = Value::Array([get("provider"), get("symbol"), fp, get("message")].iter().map(|v| v.cloned().unwrap_or(Value::Null)).collect());
        Sha256::digest(js::stringify(&key, 0).as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
    };
    let unusual = match get("unusual") {
        Some(u @ (Value::Object(_) | Value::Array(_))) => {
            let ug = |k: &str| js::get(u, k);
            Some(json!({
                "kind": slice16(&str_or(ug("kind"), || "pair".into()), 10),
                "side": if ug("side").and_then(Value::as_str) == Some("sell") { "sell" } else { "buy" },
                "foreign": n(ug("foreign")),
                "institution": n(ug("institution")),
                "total": n(ug("total")),
                "price": n(ug("price")),
                "change": n(ug("change")),
                // An array has the built-in method `at`: JS String([].at).slice(0,10) is "function a".
                "at": if u.is_array() { "function a".to_string() } else { slice16(&str_or(ug("at"), String::new), 10) },
            }))
        }
        _ => None,
    };
    let mut row = Map::new();
    row.insert("id".into(), json!(id));
    row.insert("provider".into(), json!(slice16(&str_or(get("provider"), || "toss".into()), 20)));
    row.insert("symbol".into(), json!(slice16(&str_of(get("symbol")), 30)));
    if js::truthy(get("name")) {
        row.insert("name".into(), json!(slice16(&str_of(get("name")), 60)));
    }
    row.insert("title".into(), json!(slice16(&str_or(get("title"), || l("en103.main.flowHist.title")), 160)));
    row.insert("message".into(), json!(slice16(&str_or(get("message"), String::new), 2000)));
    row.insert("date".into(), json!(slice16(&str_or(get("time"), String::new), 40)));
    row.insert("receivedAt".into(), now);
    row.insert("flow".into(), flow);
    if let Some(u) = unusual {
        row.insert("unusual".into(), u);
    }
    Ok(Some(Value::Object(row)))
}

/// `new FlowHistory(file)`: rows of the JSON array in `file` (missing file = empty).
pub struct FlowHistory {
    pub file: PathBuf,
    rows: Vec<Value>,
}

impl FlowHistory {
    /// The JS constructor (throws on unreadable/unparsable file, or the localized format error when not an array).
    pub fn open(file: impl Into<PathBuf>) -> Result<Self, String> {
        let file = file.into();
        let mut rows = Vec::new();
        if file.exists() {
            let bytes = std::fs::read(&file).map_err(|e| e.to_string())?;
            let s: Value = penny_core::user_json::parse(&String::from_utf8_lossy(&bytes)).map_err(|e| e.to_string())?;
            match s {
                Value::Array(mut a) => {
                    a.truncate(LIMIT);
                    rows = a;
                }
                _ => return Err(l("en103.main.flowHist.format")),
            }
        }
        Ok(Self { file, rows })
    }

    pub fn list(&self) -> Value {
        Value::Array(self.rows.clone())
    }

    /// `append(payload, now)` -> `{added:false}` | `{added:false,row:<earlier row>}` | `{added:true,row}`.
    pub fn append(&mut self, payload: Option<&Value>, now: Option<Value>) -> Result<Value, String> {
        let Some(row) = flow_record(payload, now)? else {
            return Ok(json!({"added": false}));
        };
        // the same numbers for the same symbol are one piece of news, whatever else changed around them
        let same = |r: &Value, k: &str| js::strict_eq(js::get(r, k), row.get(k));
        for r in &self.rows {
            if r.is_null() {
                return Err("Cannot read properties of null (reading 'id')".into());
            }
            if same(r, "id") || (same(r, "provider") && same(r, "symbol") && same(r, "message")) {
                return Ok(json!({"added": false, "row": r.clone()}));
            }
        }
        let mut next = Vec::with_capacity(self.rows.len() + 1);
        next.push(row.clone());
        next.extend(self.rows.iter().take(LIMIT - 1).cloned());
        let next = Value::Array(next);
        let mut tmp = self.file.clone().into_os_string();
        tmp.push(".tmp");
        if let Some(dir) = self.file.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        js::write_atomic(&self.file, Path::new(&tmp), &js::stringify(&next, 0))?;
        let Value::Array(next) = next else { unreachable!() };
        self.rows = next;
        Ok(json!({"added": true, "row": row}))
    }
}

// ---- contract harness only (PENNY_S10_TEST=1, no app): compared with flow-history.cjs ----

static TEST: Mutex<Option<HashMap<String, FlowHistory>>> = Mutex::new(None);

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
    Ok(match op {
        "record" => flow_record(a(0).as_ref(), a(1))?.unwrap_or(Value::Null),
        "open" => {
            let h = FlowHistory::open(a(1).as_ref().map(js::to_js_string).unwrap_or_default())?;
            map.insert(name, h);
            Value::Null
        }
        "list" => map.get(&name).ok_or("no instance")?.list(),
        "append" => map.get_mut(&name).ok_or("no instance")?.append(a(1).as_ref(), a(2))?,
        "limit" => json!(LIMIT),
        _ => return Err(format!("unknown op {op}")),
    })
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    if ctx.app.is_some() || std::env::var("PENNY_S10_TEST").as_deref() != Ok("1") {
        return;
    }
    r.handle("__test:hubsmall:flow", |c| async move {
        let op = c.arg(0).as_str().unwrap_or("").to_string();
        let args = c.args.get(1).cloned().unwrap_or(Value::Null);
        Ok(match test_op(&op, &args) {
            Ok(v) => json!({"ok": true, "value": crate::ipc::wrap(v)}),
            Err(m) => json!({"ok": false, "error": m}),
        })
    });
}
