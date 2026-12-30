//! Port of `broker-flow.cjs`: investor-flow (수급) and program-trading helpers shared by the broker engines.
//! No IPC channels of its own; later Rust ports of broker-backend / broker-engine / broker-accounts / daishin-engine /
//! meritz-engine call these `pub fn`s: `number`, `symbol_of`, `date_of`, `today`, `normalize_flow`, `load_flow`
//! (engine behind the `FlowEngine` trait), `parse_program`. Also `prop` / `iso_string` (JS property read and
//! `Date#toISOString` with the same TypeError / RangeError texts) for callers that need the same rules.
//! Values stay `serde_json::Value`s so odd inputs (numbers where strings are expected, nulls, arrays) behave like the JS.
//! Differences (documented, not reachable from real broker data):
//! - `now` is an `f64` (the JS callers always pass `Date.now()` / `engine.clock()`); a non-number `now` is not modelled.
//! - The sort in `normalize_flow` reproduces V8's TimSort for fewer than 64 rows (same comparator calls, so a
//!   non-string date throws `b.date.localeCompare is not a function` in the same cases); for 64+ rows the order is the
//!   same (stable sort) but which odd input throws may differ.
//! - `JSON.parse` in `parse_program` is serde_json: numbers beyond f64 range and lone `\uD800` escapes are rejected
//!   (the JS would parse them), so such a message gives `[]`.
//! - A lone surrogate made by a UTF-16 index into a string cannot exist in Rust; it becomes U+FFFD.
#![allow(dead_code)] // pub API for later Rust callers (broker-backend, broker-engine, ...)
use super::main_locale::l;
use crate::ipc::{Ctx, Router};
use penny_core::app_preferences::jsjson as js;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What `loadFlow` uses of a broker engine (`engine.provider`, `engine.clock()`, `engine.profile.demo`,
/// `engine.request(path, opts)` resolving to `{data, ...}`, and `engine.flow({symbol, mode})` for daishin).
pub trait FlowEngine: Send + Sync {
    fn provider(&self) -> String;
    fn clock(&self) -> f64;
    fn demo(&self) -> bool;
    fn request<'a>(&'a self, path: &'a str, opts: Value) -> BoxFuture<'a, Result<Value, String>>;
    fn flow<'a>(&'a self, req: Value) -> BoxFuture<'a, Result<Value, String>>;
}

fn read_err(of: &str, key: &str) -> String {
    format!("Cannot read properties of {of} (reading '{key}')")
}

/// `v[key]` with JS rules: `None` is undefined; reading from null/undefined is the V8 TypeError text;
/// strings and arrays answer index keys and `length`; other primitives have no own properties here.
pub fn prop(v: Option<&Value>, key: &str) -> Result<Option<Value>, String> {
    let index = || -> Option<usize> {
        if key == "0" || (!key.is_empty() && !key.starts_with('0') && key.bytes().all(|b| b.is_ascii_digit())) {
            key.parse().ok()
        } else {
            None
        }
    };
    Ok(match v {
        None => return Err(read_err("undefined", key)),
        Some(Value::Null) => return Err(read_err("null", key)),
        Some(Value::Object(m)) => m.get(key).cloned(),
        Some(Value::Array(a)) => {
            if key == "length" {
                Some(json!(a.len()))
            } else {
                index().and_then(|i| a.get(i).cloned())
            }
        }
        Some(Value::String(s)) => {
            let u: Vec<u16> = s.encode_utf16().collect();
            if key == "length" {
                Some(json!(u.len()))
            } else {
                index().and_then(|i| u.get(i).map(|c| Value::String(String::from_utf16_lossy(&[*c]))))
            }
        }
        Some(_) => None,
    })
}

/// `v?.[key]`
pub fn opt_prop(v: Option<&Value>, key: &str) -> Option<Value> {
    match v {
        None | Some(Value::Null) => None,
        _ => prop(v, key).ok().flatten(),
    }
}

/// `String(v)` where `None` is undefined.
pub fn str_of(v: Option<&Value>) -> String {
    v.map(js::to_js_string).unwrap_or_else(|| "undefined".into())
}

/// `String(v||'')`
fn str_or_empty(v: Option<&Value>) -> String {
    if js::truthy(v) {
        str_of(v)
    } else {
        String::new()
    }
}

fn days_to_civil(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// `new Date(t).toISOString()` (TimeClip included); `Err("Invalid time value")` like the RangeError.
pub fn iso_string(t: f64) -> Result<String, String> {
    if !t.is_finite() || t.abs() > 8.64e15 {
        return Err("Invalid time value".into());
    }
    let t = t.trunc() as i64;
    let days = t.div_euclid(86_400_000);
    let ms = t.rem_euclid(86_400_000);
    let (y, m, d) = days_to_civil(days);
    let year = if (0..=9999).contains(&y) {
        format!("{y:04}")
    } else {
        format!("{}{:06}", if y < 0 { '-' } else { '+' }, y.abs())
    };
    Ok(format!(
        "{year}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    ))
}

/// Signed quantities stay signed. Missing data is null (`None`), never a fabricated zero.
pub fn number(v: Option<&Value>) -> Option<f64> {
    let v = match v {
        None | Some(Value::Null) => return None,
        Some(v) => v,
    };
    let s = js::to_js_string(v);
    if js::trim(&s).is_empty() {
        return None;
    }
    let s = s.replace(',', "");
    let s = match s.strip_prefix("--") {
        Some(r) => format!("-{r}"),
        None => s,
    };
    let n = js::to_number(Some(&Value::String(s)));
    n.is_finite().then_some(n)
}

fn num_val(n: Option<f64>) -> Value {
    n.map(js::num).unwrap_or(Value::Null)
}

/// `/^\d[0-9A-Z]{5}$/`
fn is_code(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 6 && s.is_ascii() && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}

fn is_digits(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|c| c.is_ascii_digit())
}

/// Domestic 6-character code, upper-cased; error text `ui.9ba23dbc2fd2`.
pub fn symbol_of(v: Option<&Value>) -> Result<String, String> {
    let s = js::trim(&str_or_empty(v)).to_uppercase();
    if !is_code(&s) {
        return Err(l("ui.9ba23dbc2fd2"));
    }
    Ok(s)
}

/// `YYYYMMDD` that is a real calendar day (proleptic Gregorian, as `Date` checks it), else `None`.
pub fn date_of(v: Option<&Value>) -> Option<String> {
    let s = str_or_empty(v);
    if !is_digits(&s, 8) {
        return None;
    }
    let (y, m, d): (i64, u32, u32) = (s[..4].parse().ok()?, s[4..6].parse().ok()?, s[6..].parse().ok()?);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let dim = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    (d >= 1 && d <= dim).then_some(s)
}

/// Korean calendar day of `now` (UTC+9) as `YYYYMMDD` (all '-' removed, like the JS for 6-digit years).
pub fn today(now: f64) -> Result<String, String> {
    let iso = iso_string(now + 9.0 * 3_600_000.0)?;
    Ok(iso.chars().take(10).filter(|c| *c != '-').collect())
}

fn list(v: Option<Value>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a,
        Some(o @ Value::Object(_)) => vec![o],
        _ => Vec::new(),
    }
}

fn row_date(r: &Map<String, Value>) -> Option<&Value> {
    r.get("date")
}

/// The comparator `(a,b)=>b.date.localeCompare(a.date)`. The dates that reach it passed `dateOf`, so they are
/// 8 ASCII digits once stringified and ICU collation equals byte order.
fn cmp_rows(a: &Map<String, Value>, b: &Map<String, Value>) -> Result<i32, String> {
    match row_date(b) {
        Some(Value::String(bd)) => {
            let ad = str_of(row_date(a));
            Ok(match bd.as_str().cmp(ad.as_str()) {
                std::cmp::Ordering::Less => -1,
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Greater => 1,
            })
        }
        _ => Err("b.date.localeCompare is not a function".into()),
    }
}

/// V8 `Array.prototype.sort` for one run (arrays shorter than 64): CountAndMakeRun, then BinaryInsertionSort.
fn v8_sort(v: &mut [Map<String, Value>]) -> Result<(), String> {
    let n = v.len();
    if n < 2 {
        return Ok(());
    }
    let mut run = 2;
    let desc = cmp_rows(&v[1], &v[0])? < 0;
    for i in 2..n {
        let o = cmp_rows(&v[i], &v[i - 1])?;
        if (desc && o >= 0) || (!desc && o < 0) {
            break;
        }
        run += 1;
    }
    if desc {
        v[..run].reverse();
    }
    for i in run..n {
        let (mut left, mut right) = (0, i);
        while left < right {
            let mid = left + ((right - left) >> 1);
            if cmp_rows(&v[i], &v[mid])? < 0 {
                right = mid;
            } else {
                left = mid + 1;
            }
        }
        v[left..=i].rotate_right(1);
    }
    Ok(())
}

fn obj(pairs: Vec<(&str, Option<Value>)>) -> Map<String, Value> {
    pairs.into_iter().filter_map(|(k, v)| v.map(|v| (k.to_string(), v))).collect()
}

/// `normalizeFlow(provider, data, {symbol, now, mode})`. `data`/`symbol`/`mode`: `None` is undefined
/// (`mode` then defaults to 'daily'); `now`: the caller's clock in ms.
pub fn normalize_flow(provider: &Value, data: Option<&Value>, symbol: Option<&Value>, now: f64, mode: Option<&Value>) -> Result<Value, String> {
    let mode = mode.cloned().unwrap_or_else(|| json!("daily"));
    let p = provider.as_str().unwrap_or("");
    let (source, note);
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let date_now = || today(now).map(Value::String);
    if p == "kis" && mode.as_str() == Some("intraday") {
        source = "HHPTJ04160200";
        note = l("ui.5a434817ccf9");
        for r in list(prop(data, "output2")?) {
            let date = date_now()?;
            let foreign = number(prop(Some(&r), "frgn_fake_ntby_qty")?.as_ref());
            let institution = number(prop(Some(&r), "orgn_fake_ntby_qty")?.as_ref());
            let slot = str_or_empty(prop(Some(&r), "bsop_hour_gb")?.as_ref());
            rows.push(obj(vec![
                ("date", Some(date)),
                ("individual", Some(Value::Null)),
                ("foreign", Some(num_val(foreign))),
                ("institution", Some(num_val(institution))),
                ("estimated", Some(json!(true))),
                ("sourceSlot", Some(json!(slot))),
            ]));
        }
    } else if matches!(p, "kis" | "kiwoom" | "ls" | "meritz") {
        // [list key, date, individual, foreign, institution, estimated rule]
        let (s, n, list_key, f): (&str, &str, &str, [&str; 4]) = match p {
            "kis" => ("FHKST01010900", "ui.748bb24f7f41", "output", ["stck_bsop_date", "prsn_ntby_qty", "frgn_ntby_qty", "orgn_ntby_qty"]),
            "kiwoom" => ("ka10059", "ui.a5f454c04cfd", "stk_invsr_orgn", ["dt", "ind_invsr", "frgnr_invsr", "orgn"]),
            "ls" => ("t1717", "ui.aa3f6ec789b0", "t1717OutBlock", ["date", "tjj0008_vol", "tjj0016_vol", "tjj0018_vol"]),
            _ => ("ohhts_1085_001r", "ui.c78b31c78782", "data", ["date", "prsn_ntby_vol", "frgn_ntby_vol", "orgn_ntby_vol"]),
        };
        source = s;
        note = l(n);
        for r in list(prop(data, list_key)?) {
            let date = prop(Some(&r), f[0])?;
            let individual = number(prop(Some(&r), f[1])?.as_ref());
            let foreign = number(prop(Some(&r), f[2])?.as_ref());
            let institution = number(prop(Some(&r), f[3])?.as_ref());
            let estimated = match p {
                // r.<date> === today(now), evaluated per row
                "kis" | "kiwoom" => {
                    let t = today(now)?;
                    js::strict_eq(prop(Some(&r), f[0])?.as_ref(), Some(&Value::String(t)))
                }
                "ls" => true,
                _ => false,
            };
            rows.push(obj(vec![
                ("date", date),
                ("individual", Some(num_val(individual))),
                ("foreign", Some(num_val(foreign))),
                ("institution", Some(num_val(institution))),
                ("estimated", Some(json!(estimated))),
            ]));
        }
    } else {
        return Err(l("ui.9b793bbc5030"));
    }
    rows.retain(|r| date_of(row_date(r)).is_some() && ["individual", "foreign", "institution"].iter().any(|k| !r.get(*k).is_none_or(Value::is_null)));
    v8_sort(&mut rows)?;
    let latest = rows.first().cloned().map(Value::Object).unwrap_or(Value::Null);
    let received = iso_string(now)?;
    let out = obj(vec![
        ("provider", Some(provider.clone())),
        ("symbol", symbol.cloned()),
        ("source", Some(json!(source))),
        ("venue", Some(json!("KRX"))),
        ("unit", Some(json!("shares"))),
        ("mode", Some(mode)),
        ("receivedAt", Some(json!(received))),
        ("rows", Some(Value::Array(rows.into_iter().take(60).map(Value::Object).collect()))),
        ("latest", Some(latest)),
        ("note", Some(json!(note))),
    ]);
    Ok(Value::Object(out))
}

/// `loadFlow(engine, req)`: `req` `None` is undefined (defaults to `{}`).
pub async fn load_flow(engine: &dyn FlowEngine, req: Option<&Value>) -> Result<Value, String> {
    let empty = json!({});
    let req = req.unwrap_or(&empty);
    let symbol = symbol_of(prop(Some(req), "symbol")?.as_ref())?;
    let p = engine.provider();
    let now = engine.clock();
    let m = prop(Some(req), "mode")?;
    let mode = if js::truthy(m.as_ref()) { m.unwrap() } else { json!("daily") };
    let intraday = match mode.as_str() {
        Some("daily") => false,
        Some("intraday") => true,
        _ => return Err(l("ui.55c74af80022")),
    };
    if p == "daishin" {
        return engine.flow(json!({"symbol": symbol, "mode": mode})).await;
    }
    let date = today(now)?;
    let result = match p.as_str() {
        "kis" => {
            if intraday {
                if engine.demo() {
                    return Err(l("ui.40386744fdc1"));
                }
                engine
                    .request("/uapi/domestic-stock/v1/quotations/investor-trend-estimate", json!({"tr": "HHPTJ04160200", "query": {"MKSC_SHRN_ISCD": symbol}}))
                    .await?
            } else {
                engine
                    .request("/uapi/domestic-stock/v1/quotations/inquire-investor", json!({"tr": "FHKST01010900", "query": {"FID_COND_MRKT_DIV_CODE": "J", "FID_INPUT_ISCD": symbol}}))
                    .await?
            }
        }
        "kiwoom" => {
            if intraday {
                return Err(l("ui.75033f50c592"));
            }
            engine
                .request("/api/dostk/stkinfo", json!({"tr": "ka10059", "body": {"dt": date, "stk_cd": symbol, "amt_qty_tp": "2", "trde_tp": "0", "unit_tp": "1"}}))
                .await?
        }
        "ls" => {
            engine
                .request("/stock/frgr-itt", json!({"tr": "t1717", "body": {"t1717InBlock": {"shcode": symbol, "gubun": "0", "fromdt": "", "todt": date, "exchgubun": "K"}}}))
                .await?
        }
        "meritz" => {
            if intraday {
                return Err(l("ui.ab2d5ddc8702"));
            }
            let from = today(now - 90.0 * 86_400_000.0)?;
            engine.request("/market/v1/investors", json!({"query": {"mrkt_div_code": "J", "iscd": symbol, "from": from, "to": date}})).await?
        }
        _ => return Err(l("ui.9b793bbc5030")),
    };
    let data = prop(Some(&result), "data")?;
    normalize_flow(&Value::String(p), data.as_ref(), Some(&json!(symbol)), now, Some(&mode))
}

/// `parseProgram(provider, message, now)`: program-trading net quantity from a realtime message (string or parsed).
/// `message` `None` is undefined.
pub fn parse_program(provider: &Value, message: Option<&Value>, now: f64) -> Result<Vec<Value>, String> {
    let d: Option<Value> = match message {
        Some(Value::String(s)) => match serde_json::from_str(s) {
            Ok(v) => Some(v),
            Err(_) => return Ok(Vec::new()),
        },
        m => m.cloned(),
    };
    let d = d.as_ref();
    let mut records: Vec<Map<String, Value>> = Vec::new();
    let p = provider.as_str();
    if p == Some("kiwoom") {
        let items = if opt_prop(d, "trnm").as_ref().and_then(Value::as_str) == Some("REAL") {
            let data = prop(d, "data")?;
            if js::truthy(data.as_ref()) {
                match data {
                    Some(Value::Array(a)) => a,
                    _ => return Err("(intermediate value)(intermediate value)(intermediate value).filter is not a function".into()),
                }
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        for r in items {
            if prop(Some(&r), "type")?.as_ref().and_then(Value::as_str) != Some("0w") {
                continue;
            }
            let item = str_of(prop(Some(&r), "item")?.as_ref());
            let symbol = item.strip_suffix("_AL").or_else(|| item.strip_suffix("_NX")).unwrap_or(&item).to_string();
            let values = prop(Some(&r), "values")?;
            let time = opt_prop(values.as_ref(), "20");
            let net = number(opt_prop(values.as_ref(), "210").as_ref());
            let venue = if item.ends_with("_AL") {
                "KRX+NXT"
            } else if item.ends_with("_NX") {
                "NXT"
            } else {
                "KRX"
            };
            records.push(obj(vec![
                ("symbol", Some(json!(symbol))),
                ("time", time),
                ("net", Some(num_val(net))),
                ("source", Some(json!("0w"))),
                ("venue", Some(json!(venue))),
            ]));
        }
    }
    let tr = opt_prop(opt_prop(d, "header").as_ref(), "tr_cd");
    if p == Some("ls") && matches!(tr.as_ref().and_then(Value::as_str), Some("PH_" | "KH_")) {
        let body = prop(d, "body")?;
        let r = if js::truthy(body.as_ref()) { body.unwrap() } else { json!({}) };
        let header = prop(d, "header")?;
        let sh = prop(Some(&r), "shcode")?;
        let symbol = if js::truthy(sh.as_ref()) {
            sh.unwrap()
        } else {
            json!(js::trim(&str_or_empty(prop(header.as_ref(), "tr_key")?.as_ref())))
        };
        let time = prop(Some(&r), "time")?;
        let net = number(prop(Some(&r), "tvol")?.as_ref());
        records.push(obj(vec![
            ("symbol", Some(symbol)),
            ("time", time),
            ("net", Some(num_val(net))),
            ("source", prop(header.as_ref(), "tr_cd")?),
            ("venue", Some(json!("KRX"))),
        ]));
    }
    let mut out = Vec::new();
    for mut r in records {
        if !is_code(&str_of(r.get("symbol"))) || r.get("net").is_none_or(Value::is_null) || !is_digits(&str_or_empty(r.get("time")), 6) {
            continue;
        }
        let net = r.get("net").cloned();
        r.insert("provider".into(), provider.clone());
        r.insert("program".into(), net.unwrap_or(Value::Null));
        r.insert("unit".into(), json!("shares"));
        r.insert("date".into(), json!(today(now)?));
        r.insert("receivedAt".into(), json!(iso_string(now)?));
        r.insert("estimated".into(), json!(false));
        out.push(Value::Object(r));
    }
    Ok(out)
}

// ---- contract harness only (PENNY_S10_TEST=1, no app): the functions above, compared with broker-flow.cjs ----

struct TestEngine {
    provider: String,
    now: f64,
    demo: bool,
    responses: Value,
    requests: Mutex<Vec<Value>>,
}

impl FlowEngine for TestEngine {
    fn provider(&self) -> String {
        self.provider.clone()
    }
    fn clock(&self) -> f64 {
        self.now
    }
    fn demo(&self) -> bool {
        self.demo
    }
    fn request<'a>(&'a self, path: &'a str, opts: Value) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(json!([path, opts]));
            // like the JS fake: responses[path] ?? {data:{}}
            Ok(self.responses.get(path).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!({"data": {}})))
        })
    }
    fn flow<'a>(&'a self, req: Value) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let mut m = Map::new();
            m.insert("daishin".into(), json!(true));
            if let Value::Object(o) = req {
                m.extend(o);
            }
            Ok(Value::Object(m))
        })
    }
}

/// Element `i` of the test's argument list; `None` when missing or `undefined`.
pub(crate) fn test_arg(args: &Value, i: usize) -> Option<Value> {
    let v = args.get(i)?;
    if crate::ipc::is_undef(v) {
        None
    } else {
        Some(crate::ipc::unwrap(v.clone()))
    }
}

async fn test_op(op: &str, args: &Value) -> Result<Value, String> {
    let a = |i| test_arg(args, i);
    let f = |i| a(i).as_ref().map(|v| js::to_number(Some(v))).unwrap_or(f64::NAN);
    Ok(match op {
        "number" => num_val(number(a(0).as_ref())),
        "symbolOf" => json!(symbol_of(a(0).as_ref())?),
        "dateOf" => date_of(a(0).as_ref()).map(Value::String).unwrap_or(Value::Null),
        "today" => json!(today(f(0))?),
        "iso" => json!(iso_string(f(0))?),
        "normalizeFlow" => {
            let o = a(2);
            let o = o.as_ref();
            let now = opt_prop(o, "now").map(|v| js::to_number(Some(&v))).unwrap_or(0.0);
            normalize_flow(&a(0).unwrap_or(Value::Null), a(1).as_ref(), opt_prop(o, "symbol").as_ref(), now, opt_prop(o, "mode").as_ref())?
        }
        "parseProgram" => Value::Array(parse_program(&a(0).unwrap_or(Value::Null), a(1).as_ref(), f(2))?),
        "loadFlow" => {
            let e = a(0).unwrap_or(Value::Null);
            let eng = TestEngine {
                provider: str_of(e.get("provider")),
                now: e.get("now").and_then(Value::as_f64).unwrap_or(0.0),
                demo: js::truthy(e.get("demo")),
                responses: e.get("responses").cloned().unwrap_or(Value::Null),
                requests: Mutex::new(Vec::new()),
            };
            let r = load_flow(&eng, a(1).as_ref()).await;
            let reqs = Value::Array(eng.requests.lock().unwrap().clone());
            match r {
                Ok(v) => json!({"result": v, "requests": reqs}),
                Err(m) => json!({"error": m, "requests": reqs}),
            }
        }
        _ => return Err(format!("unknown op {op}")),
    })
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    if ctx.app.is_some() || std::env::var("PENNY_S10_TEST").as_deref() != Ok("1") {
        return;
    }
    r.handle("__test:hubsmall:broker", |c| async move {
        let op = c.arg(0).as_str().unwrap_or("").to_string();
        let args = c.args.get(1).cloned().unwrap_or(Value::Null);
        Ok(match test_op(&op, &args).await {
            Ok(v) => json!({"ok": true, "value": crate::ipc::wrap(v)}),
            Err(m) => json!({"ok": false, "error": m}),
        })
    });
}
