//! Port of the `crypto-backend.cjs` glue (`rust-host/proxy/crypto-backend.cjs`): `crypto:bars|markets|quotes`.
//! Symbol / interval checks, candle parsing, the per-(symbol, interval) bar stores and URL building are
//! `penny_core::crypto_backend`; here: the serialized request queue with its 180 ms spacing, the in-flight dedupe,
//! the userData/crypto-history/<SYMBOL>_<interval>.json.gz files, the markets / quotes caches and the localized errors.
//! Differences: a network failure is "fetch failed" for every cause (undici adds a timeout text only on abort);
//! V8's SyntaxError text for a non-JSON answer is reproduced for the common shapes only (market_common::json_parse_error).
use super::main_locale::t;
use super::market_common::{arg, envelope, json_parse_error, now_ms, or_obj, truthy, write_replace};
use crate::ipc::{Ctx, Router};
use penny_core::crypto_backend as core;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

type Job = Arc<tokio::sync::OnceCell<Result<Value, String>>>;

pub struct Backend {
    dir: PathBuf,
    core: Mutex<core::Core>,
    requests: Mutex<HashMap<String, Job>>,
    /// the serialized queue: holds `nextRequest` and is locked for the whole request, like the promise chain
    queue: tokio::sync::Mutex<f64>,
    markets: tokio::sync::Mutex<Option<Value>>,
    quotes: Mutex<Vec<(String, f64, Value)>>,
}
static SVC: OnceLock<Arc<Backend>> = OnceLock::new();

/// `fix(e)`: "@@key" / "@@key|{json params}" tokens of the core become the localized text
pub fn fix(m: String) -> String {
    let Some(r) = m.strip_prefix("@@").filter(|_| m != "@@badjson") else { return m };
    match r.find('|') {
        None => t(r, &[]),
        Some(i) => {
            let params: Value = serde_json::from_str(&r[i + 1..]).unwrap_or(Value::Null);
            let vals: Vec<(&str, String)> = params.as_object().map(|o| o.iter().map(|(k, v)| (k.as_str(), crate::jsutil::js_string(v))).collect()).unwrap_or_default();
            t(&r[..i], &vals)
        }
    }
}
/// `nat(fn, text)`: a core that could not parse the answer throws JSON.parse's SyntaxError of that text
fn nat(r: Result<Value, String>, text: &str) -> Result<Value, String> {
    r.map_err(|e| if e == "@@badjson" && serde_json::from_str::<Value>(text).is_err() { json_parse_error(text) } else { fix(e) })
}
fn parse_text(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|_| "@@badjson".to_string())
}
fn provider_of(symbol: &str) -> &'static str {
    if symbol.starts_with("KRW-") {
        "upbit"
    } else {
        "binance"
    }
}
fn validate(symbol: &str, interval: &Value) -> Result<(), String> {
    core::validate(symbol, interval.as_str().unwrap_or("\u{0}")).map_err(fix)
}
fn gunzip(b: &[u8]) -> Option<String> {
    let mut out = String::new();
    flate2::read::MultiGzDecoder::new(b).read_to_string(&mut out).ok()?;
    Some(out)
}
fn gzip(b: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = e.write_all(b);
    e.finish().unwrap_or_default()
}
fn net_error(e: &impl std::fmt::Display) -> String {
    let s = e.to_string();
    if s.starts_with("replay:") {
        s
    } else {
        "fetch failed".into()
    }
}

impl Backend {
    fn new(dir: PathBuf) -> Backend {
        let _ = std::fs::create_dir_all(&dir);
        Backend { dir, core: Mutex::new(core::Core::default()), requests: Mutex::new(HashMap::new()), queue: tokio::sync::Mutex::new(0.0), markets: tokio::sync::Mutex::new(None), quotes: Mutex::new(Vec::new()) }
    }
    fn file(&self, s: &str, i: &str) -> PathBuf {
        self.dir.join(format!("{s}_{i}.json.gz"))
    }
    fn ensure(&self, s: &str, i: &str) -> String {
        let key = format!("{s}|{i}");
        let mut c = self.core.lock().unwrap();
        if !c.has(&key) {
            let text = std::fs::read(self.file(s, i)).ok().and_then(|b| gunzip(&b)).unwrap_or_else(|| "[]".into());
            c.load(&key, &text);
        }
        key
    }
    async fn request(&self, url: &str) -> Result<String, String> {
        let mut next = self.queue.lock().await;
        let wait = (*next - now_ms()).max(0.0);
        if wait > 0.0 {
            tokio::time::sleep(std::time::Duration::from_millis(wait as u64)).await;
        }
        *next = now_ms() + 180.0;
        let (status, text) = core::get(url, 15000).await.map_err(|e| net_error(&e))?;
        if !(200..300).contains(&status) {
            return Err(if status == 429 { t("ui.0168fb5e5651", &[]) } else { t("ui.c2c1b77b642c", &[("p0", status.to_string())]) });
        }
        Ok(text)
    }
    pub async fn bars(self: &Arc<Self>, a: &Value) -> Result<Value, String> {
        let g = |k: &str| a.get(k).cloned().unwrap_or(Value::Null);
        let symbol = if a.get("symbol").is_none() { "UNDEFINED".to_string() } else { crate::jsutil::js_string(&g("symbol")).to_uppercase() };
        let interval = g("interval");
        validate(&symbol, &interval)?;
        let interval = interval.as_str().unwrap_or_default().to_string();
        let provider = provider_of(&symbol);
        let key = self.ensure(&symbol, &interval);
        let num = |v: &Value| -> f64 { if a.get("countBack").is_none() { 200.0 } else { js_number(v) } };
        let cb = num(&g("countBack"));
        let cb = if cb.is_nan() || cb == 0.0 { 200.0 } else { cb };
        let limit = cb.clamp(1.0, 200.0);
        let before = g("before");
        let bnum = js_number(&before);
        let anchor = if bnum.is_nan() || bnum == 0.0 { f64::INFINITY } else { bnum };
        let count = cb.clamp(1.0, 5000.0);
        let has_before = truthy(&before);
        let plan = self
            .core
            .lock()
            .unwrap()
            .plan(&key, &symbol, &interval, count, limit, has_before, if has_before { bnum } else { 0.0 }, anchor, truthy(&g("noCache")), truthy(&g("cacheOnly")), now_ms())
            .map_err(fix)?;
        if let Some(r) = plan.get("result") {
            return Ok(r.clone());
        }
        let rkey = format!("{symbol}|{interval}|{}|{}", if has_before { crate::jsutil::js_string(&before) } else { "latest".into() }, crate::jsutil::js_num(limit));
        let (job, first) = {
            let mut m = self.requests.lock().unwrap();
            match m.get(&rkey) {
                Some(j) => (j.clone(), false),
                None => {
                    let j: Job = Arc::new(tokio::sync::OnceCell::new());
                    m.insert(rkey.clone(), j.clone());
                    (j, true)
                }
            }
        };
        let me = self.clone();
        let fetch = plan.get("fetch").cloned().unwrap_or(Value::Null);
        let r = job
            .get_or_init(|| async move {
                let task = async {
                    if let Some(e) = fetch.get("error").filter(|e| truthy(e)) {
                        return Err(crate::jsutil::js_string(e));
                    }
                    let url = fetch.get("url").and_then(|u| u.as_str()).unwrap_or_default().to_string();
                    let text = me.request(&url).await?;
                    let out = {
                        let parsed = parse_text(&text);
                        let mut c = me.core.lock().unwrap();
                        nat(parsed.and_then(|p| c.apply(&key, &p, provider, has_before, limit, now_ms())), &text)?
                    };
                    let snap = me.core.lock().unwrap().snapshot(&key);
                    write_replace(&me.file(&symbol, &interval), &gzip(snap.as_bytes()))?;
                    Ok(out)
                };
                match task.await {
                    Ok(v) => Ok(v),
                    Err(error) => {
                        let list = me.core.lock().unwrap().available_json(&key, anchor, limit);
                        if list.as_array().is_some_and(|l| !l.is_empty()) {
                            Ok(json!({"bars": list, "cached": true, "stale": true, "error": error, "hasMore": true}))
                        } else {
                            Err(error)
                        }
                    }
                }
            })
            .await
            .clone();
        if first {
            self.requests.lock().unwrap().remove(&rkey);
        }
        r
    }
    pub async fn markets(&self) -> Result<Value, String> {
        let mut cache = self.markets.lock().await;
        if let Some(v) = cache.as_ref() {
            return Ok(v.clone());
        }
        let map = |p: &'static str, url: &'static str| async move {
            let text = self.request(url).await?;
            let parsed = parse_text(&text);
            nat(parsed.and_then(|v| if p == "upbit" { core::upbit_markets(&v) } else { core::binance_markets(&v) }), &text)
        };
        let (a, b) = tokio::join!(map("upbit", "https://api.upbit.com/v1/market/all?is_details=false"), map("binance", "https://data-api.binance.vision/api/v3/exchangeInfo"));
        let mut all = Vec::new();
        for r in [a, b].into_iter().flatten() {
            match r {
                Value::Array(x) => all.extend(x),
                x => all.push(x),
            }
        }
        if all.is_empty() {
            *cache = None;
            return Ok(json!([]));
        }
        *cache = Some(Value::Array(all.clone()));
        Ok(Value::Array(all))
    }
    pub async fn quotes(&self, a: &Value) -> Result<Value, String> {
        let syms = a.get("symbols").filter(|s| truthy(s)).cloned().unwrap_or(json!([]));
        let mut list: Vec<String> = Vec::new();
        let items: Vec<Value> = match &syms {
            Value::Array(x) => x.clone(),
            Value::String(s) => s.chars().map(|c| Value::String(c.to_string())).collect(),
            Value::Object(_) => return Err("object is not iterable (cannot read property Symbol(Symbol.iterator))".into()),
            Value::Bool(b) => return Err(format!("boolean {b} is not iterable (cannot read property Symbol(Symbol.iterator))")),
            x => return Err(format!("number {} is not iterable (cannot read property Symbol(Symbol.iterator))", crate::jsutil::js_string(x))),
        };
        let mut seen: Vec<Value> = Vec::new();
        for x in items {
            if !seen.contains(&x) {
                seen.push(x);
            }
        }
        for x in seen.into_iter().take(50) {
            list.push(if x.is_null() { "null".into() } else { crate::jsutil::js_string(&x) });
        }
        for s in &list {
            validate(s, &json!("1m"))?;
        }
        let mut sorted = list.clone();
        sorted.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        let key = sorted.join(",");
        let now = now_ms();
        if let Some((_, at, data)) = self.quotes.lock().unwrap().iter().find(|(k, _, _)| *k == key) {
            if now - at < 3000.0 {
                return Ok(data.clone());
            }
        }
        let up: Vec<String> = list.iter().filter(|s| provider_of(s) == "upbit").cloned().collect();
        let bin: Vec<String> = list.iter().filter(|s| provider_of(s) == "binance").cloned().collect();
        let mut result = Vec::new();
        for (p, group) in [("upbit", up), ("binance", bin)] {
            if group.is_empty() {
                continue;
            }
            let text = self.request(&core::quotes_url(p, &group)).await?;
            let parsed = parse_text(&text);
            match nat(parsed.and_then(|v| core::quotes_rows(p, &v)), &text)? {
                Value::Array(x) => result.extend(x),
                x => result.push(x),
            }
        }
        let data = Value::Array(result);
        let mut q = self.quotes.lock().unwrap();
        // Map.set on an existing key keeps its place
        if let Some(e) = q.iter_mut().find(|(k, _, _)| *k == key) {
            e.1 = now_ms();
            e.2 = data.clone();
        } else {
            q.push((key, now_ms(), data.clone()));
        }
        if q.len() > 100 {
            q.remove(0);
        }
        Ok(data)
    }
}

/// `Number(v)` for JSON values
pub fn js_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(*b as u8),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => {
            let t = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
            if t.is_empty() {
                return 0.0;
            }
            let lower = t.to_ascii_lowercase();
            if let Some(h) = lower.strip_prefix("0x") {
                return i64::from_str_radix(h, 16).map(|x| x as f64).unwrap_or(f64::NAN);
            }
            if let Some(h) = lower.strip_prefix("0o") {
                return i64::from_str_radix(h, 8).map(|x| x as f64).unwrap_or(f64::NAN);
            }
            if let Some(h) = lower.strip_prefix("0b") {
                return i64::from_str_radix(h, 2).map(|x| x as f64).unwrap_or(f64::NAN);
            }
            match t {
                "Infinity" | "+Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                _ if t.contains("inf") || t.contains("nan") || t.contains("NaN") || t.contains("Inf") => f64::NAN,
                _ => t.parse::<f64>().unwrap_or(f64::NAN),
            }
        }
        Value::Array(a) => match a.len() {
            0 => 0.0,
            1 => js_number(&Value::String(crate::jsutil::js_string(&a[0]))),
            _ => f64::NAN,
        },
        Value::Object(_) => f64::NAN,
    }
}

pub fn service(ctx: &Ctx) -> Arc<Backend> {
    SVC.get_or_init(|| Arc::new(Backend::new(ctx.user_data.join("crypto-history")))).clone()
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let b = service(ctx);
    for name in ["crypto:bars", "crypto:markets", "crypto:quotes"] {
        let b = b.clone();
        r.handle(name, move |c| {
            let b = b.clone();
            async move {
                let a = or_obj(arg(&c, 0));
                let r = match name {
                    "crypto:bars" => b.bars(&a).await,
                    "crypto:markets" => b.markets().await,
                    _ => b.quotes(&a).await,
                };
                Ok(envelope(r))
            }
        });
    }
}
