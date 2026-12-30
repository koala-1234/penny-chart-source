//! Port of the `coin-flow.cjs` glue (`rust-host/proxy/coin-flow.cjs`): `coinflow:data|status|configure|remove|history|queue`.
//! Response mapping and aggregation are `penny_core::coin_flow`; here: the settings file and the encrypted Coinalyze key
//! (safeStorage = DPAPI), the tab / Coinalyze / chart-layer caches and in-flight jobs, the Coinalyze rate limiter
//! (38 symbol-requests a minute, one count at a time, 429 retries), the Binance futures symbol memory, the assembly of the
//! series objects and the localized texts.
//! Differences: the shared "markets" / "Hyperliquid meta" loads are a lock + flag instead of one shared promise (a caller
//! that waited on a failed load tries again instead of getting the same rejection); network failures read "fetch failed";
//! V8's SyntaxError text for non-JSON answers is reproduced for the common shapes only.
use super::main_locale::t;
use super::market_common::{arg, envelope, json_parse_error, now_ms, or_obj, secure, truthy, write_replace};
use crate::ipc::{Ctx, Router};
use penny_core::coin_flow as core;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const HOURS: f64 = 168.0;
const H: f64 = 3600e3;
const COINS: [&str; 5] = ["BTC", "ETH", "SOL", "XRP", "DOGE"];
const CZ: &str = "https://api.coinalyze.net/v1/";
const HIST_CAP: f64 = 1000.0;
const GR_BN: [f64; 12] = [60.0, 180.0, 300.0, 900.0, 1800.0, 3600.0, 7200.0, 14400.0, 21600.0, 28800.0, 43200.0, 86400.0];
const GR_CB: [f64; 6] = [60.0, 300.0, 900.0, 3600.0, 21600.0, 86400.0];
const GR_HL: [f64; 11] = [60.0, 180.0, 300.0, 900.0, 1800.0, 3600.0, 7200.0, 14400.0, 28800.0, 43200.0, 86400.0];
const GR_CZ: [f64; 10] = [60.0, 300.0, 900.0, 1800.0, 3600.0, 7200.0, 14400.0, 21600.0, 43200.0, 86400.0];
const GR_BN_OI: [f64; 9] = [300.0, 900.0, 1800.0, 3600.0, 7200.0, 14400.0, 21600.0, 43200.0, 86400.0];

type R<T> = Result<T, String>;
type Job = Arc<tokio::sync::OnceCell<Value>>;

fn l(k: &str) -> String {
    t(k, &[])
}
fn name_of(ex: usize) -> &'static str {
    ["Binance", "Coinbase", "Hyperliquid"][ex]
}
fn hour(t: f64) -> f64 {
    (t / H).floor() * H
}
fn since() -> f64 {
    hour(now_ms()) - (HOURS - 1.0) * H
}
fn num(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 9e15 {
        json!(x as i64)
    } else {
        json!(x)
    }
}
/// `new Date(ms).toISOString()`
fn iso(ms: f64) -> String {
    jiff::Timestamp::from_millisecond(ms as i64).map(|t| t.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default()
}
fn js_n(v: f64) -> String {
    crate::jsutil::js_num(v)
}
fn parse(s: &str) -> R<Value> {
    serde_json::from_str(s).map_err(|_| json_parse_error(s))
}

/// `guard(fn, texts)`: "@@badjson" / "@@notarray" let the first offending text produce JS's own error, "@@key" is localized
fn guard<T>(r: core::R<T>, texts: &[&str]) -> R<T> {
    r.map_err(|m| {
        if m == "@@badjson" {
            for x in texts {
                if serde_json::from_str::<Value>(x).is_err() {
                    return json_parse_error(x);
                }
            }
            return "invalid response".into();
        }
        if m == "@@notarray" {
            for x in texts {
                match serde_json::from_str::<Value>(x) {
                    Err(_) => return json_parse_error(x),
                    Ok(Value::Array(_)) | Ok(Value::String(_)) => {}
                    Ok(_) => return "JSON.parse is not a function or its return value is not iterable".into(),
                }
            }
            return "invalid response".into();
        }
        match m.strip_prefix("@@") {
            Some(k) => l(k),
            None => m,
        }
    })
}
fn j(r: core::R<Value>, texts: &[&str]) -> R<Value> {
    guard(r, texts)
}

struct Http {
    status: u16,
    ok: bool,
    retry: Option<String>,
    text: String,
}

pub struct CoinFlow {
    file: PathBuf,
    config: Mutex<Map<String, Value>>,
    core: Mutex<core::Core>,
    cache: Mutex<HashMap<String, (f64, Value)>>,
    running: Mutex<HashMap<String, Job>>,
    cz_cache: Mutex<HashMap<String, (f64, Vec<(String, Value)>)>>,
    last_error: Mutex<String>,
    /// 4.0.10: when a fetch with the key last worked (ms), for the 연결됨 badge
    last_ok: Mutex<f64>,
    markets_ok: AtomicBool,
    markets_lock: tokio::sync::Mutex<()>,
    hl_ok: AtomicBool,
    hl_lock: tokio::sync::Mutex<()>,
    sent: Mutex<VecDeque<(f64, f64)>>,
    line: tokio::sync::Mutex<()>,
    wait_until: Mutex<f64>,
    hist: Mutex<HashMap<String, (f64, f64, Value)>>,
    hist_run: Mutex<HashMap<String, Job>>,
    fsym: Mutex<HashMap<String, String>>,
}
static SVC: OnceLock<Arc<CoinFlow>> = OnceLock::new();

impl CoinFlow {
    fn new(root: &std::path::Path) -> CoinFlow {
        let file = root.join("coinflow-settings.json");
        let config = penny_core::user_json::read_object(&file).unwrap_or_default();
        CoinFlow {
            file,
            config: Mutex::new(config),
            core: Mutex::new(core::Core::default()),
            cache: Mutex::default(),
            running: Mutex::default(),
            cz_cache: Mutex::default(),
            last_error: Mutex::default(),
            last_ok: Mutex::new(0.0),
            markets_ok: AtomicBool::new(false),
            markets_lock: tokio::sync::Mutex::new(()),
            hl_ok: AtomicBool::new(false),
            hl_lock: tokio::sync::Mutex::new(()),
            sent: Mutex::default(),
            line: tokio::sync::Mutex::new(()),
            wait_until: Mutex::new(0.0),
            hist: Mutex::default(),
            hist_run: Mutex::default(),
            fsym: Mutex::default(),
        }
    }
    fn key(&self) -> String {
        match self.config.lock().unwrap().get("apiKeyEncrypted") {
            Some(v) if truthy(v) => secure::decrypt(&crate::jsutil::js_string(v)),
            _ => String::new(),
        }
    }
    fn keyed(&self) -> bool {
        !self.key().is_empty()
    }
    fn write(&self, next: Map<String, Value>) -> R<()> {
        write_replace(&self.file, Value::Object(next.clone()).to_string().as_bytes())?;
        *self.config.lock().unwrap() = next;
        self.cache.lock().unwrap().clear();
        self.cz_cache.lock().unwrap().clear();
        self.markets_ok.store(false, Ordering::SeqCst);
        self.core.lock().unwrap().clear_markets();
        Ok(())
    }
    pub fn status(&self) -> Value {
        let ok = *self.last_ok.lock().unwrap();
        json!({"configured": self.keyed(), "lastError": self.last_error.lock().unwrap().clone(), "lastSuccess": if ok > 0.0 { json!(ok) } else { Value::Null }})
    }
    pub fn configure(&self, p: &Value) -> R<Value> {
        let k = p.get("apiKey").cloned().unwrap_or(Value::Null);
        let raw = if truthy(&k) { crate::jsutil::js_string(&k) } else { String::new() };
        let v = super::sec_data::js_trim(&raw).to_string();
        if !(8..=128).contains(&v.len()) || !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            return Err(l("en103.main.coin.badKey"));
        }
        if !secure::available() {
            return Err(l("en103.main.coin.noEncrypt"));
        }
        let mut next = self.config.lock().unwrap().clone();
        next.insert("apiKeyEncrypted".into(), Value::String(secure::encrypt(&v)?));
        self.write(next)?;
        self.last_error.lock().unwrap().clear();
        *self.last_ok.lock().unwrap() = 0.0;
        Ok(self.status())
    }
    pub fn remove(&self) -> R<Value> {
        self.write(Map::new())?;
        self.last_error.lock().unwrap().clear();
        *self.last_ok.lock().unwrap() = 0.0;
        Ok(self.status())
    }
    pub fn queue(&self) -> Value {
        json!({"waitMs": num((*self.wait_until.lock().unwrap() - now_ms()).max(0.0))})
    }

    // ---- HTTP
    async fn raw(&self, method: &str, url: &str, headers: &[(String, String)], body: Option<String>) -> R<Http> {
        let (status, text, retry) = core::fetch(method, url, headers, body, 15000).await.map_err(|e| {
            let s = e.to_string();
            if s.starts_with("replay:") {
                s
            } else {
                "fetch failed".to_string()
            }
        })?;
        Ok(Http { status, ok: (200..300).contains(&status), retry, text })
    }
    async fn get(&self, url: &str) -> R<String> {
        let r = self.raw("GET", url, &[], None).await?;
        if !r.ok {
            return Err(match r.status {
                401 => l("en103.main.coin.keyWrong"),
                429 => l("en103.main.coin.tooMany"),
                s => format!("HTTP {s}"),
            });
        }
        Ok(r.text)
    }
    /// one Coinalyze count at a time; waits while the last minute's symbols would pass 38
    async fn slot(&self, w: f64) {
        let _turn = self.line.lock().await;
        loop {
            let now = now_ms();
            let wait = {
                let mut sent = self.sent.lock().unwrap();
                while sent.front().is_some_and(|x| now - x.0 >= 60e3) {
                    sent.pop_front();
                }
                let used: f64 = sent.iter().map(|x| x.1).sum();
                if sent.is_empty() || used + w <= 38.0 {
                    sent.push_back((now, w));
                    *self.wait_until.lock().unwrap() = 0.0;
                    return;
                }
                let ms = 60e3 - (now - sent[0].0) + 50.0;
                *self.wait_until.lock().unwrap() = now + ms;
                ms
            };
            tokio::time::sleep(std::time::Duration::from_millis(wait.max(0.0) as u64)).await;
        }
    }
    async fn cz(&self, p: &str, q: &[(&str, String)]) -> R<String> {
        let url = if q.is_empty() { format!("{CZ}{p}") } else { format!("{CZ}{p}?{}", penny_core::http::query(q)) };
        let syms = q.iter().find(|x| x.0 == "symbols").map(|x| x.1.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "x".into());
        let w = syms.split(',').count() as f64;
        let mut i = 0;
        loop {
            self.slot(w).await;
            let r = self.raw("GET", &url, &[("api_key".into(), self.key())], None).await?;
            if r.status == 429 && i < 4 {
                let n = r.retry.as_deref().map(|s| super::crypto_backend::js_number(&Value::String(s.into()))).filter(|n| !n.is_nan() && *n != 0.0).unwrap_or(10.0);
                tokio::time::sleep(std::time::Duration::from_millis((n.min(60.0) * 1000.0).max(0.0) as u64)).await;
                i += 1;
                continue;
            }
            if !r.ok {
                return Err(match r.status {
                    401 => l("en103.main.coin.keyNew"),
                    429 => l("en103.main.coin.czLimit"),
                    s => format!("HTTP {s}"),
                });
            }
            return Ok(r.text);
        }
    }
    async fn binance_klines(&self, coin: &str, futures: bool) -> R<String> {
        let h = HOURS as i64;
        self.get(&if futures {
            format!("https://fapi.binance.com/fapi/v1/klines?symbol={coin}USDT&interval=1h&limit={h}")
        } else {
            format!("https://data-api.binance.vision/api/v3/klines?symbol={coin}USDT&interval=1h&limit={h}")
        })
        .await
    }
    async fn coinbase_candles(&self, coin: &str) -> R<Vec<String>> {
        let mut pages = Vec::new();
        let end = hour(now_ms()) + H;
        let mut to = end;
        while to > since() {
            let from = since().max(to - 300.0 * H);
            let t = self.get(&format!("https://api.exchange.coinbase.com/products/{coin}-USD/candles?granularity=3600&start={}&end={}", iso(from), iso(to))).await?;
            guard(core::check_page(&t, false), &[&t])?;
            pages.push(t);
            to -= 300.0 * H;
        }
        Ok(pages)
    }
    async fn public_oi(&self, coin: &str, spot: Option<&str>) -> R<Value> {
        let h = HOURS as i64;
        let (bn_url, by_url) = (format!("https://fapi.binance.com/futures/data/openInterestHist?symbol={coin}USDT&period=1h&limit={h}"), format!("https://api.bybit.com/v5/market/open-interest?category=linear&symbol={coin}USDT&intervalTime=1h&limit=200"));
        let bn = self.get(&bn_url);
        let by = self.get(&by_url);
        let okx = async {
            let mut pages: Vec<String> = Vec::new();
            let mut end = String::new();
            for _ in 0..2 {
                let t = self.get(&format!("https://www.okx.com/api/v5/rubik/stat/contracts/open-interest-history?instId={coin}-USDT-SWAP&period=1H&limit=100{}", if end.is_empty() { String::new() } else { format!("&end={end}") })).await?;
                let v = parse(&t)?;
                pages.push(t);
                let d = v.get("data").filter(|d| truthy(d)).cloned().unwrap_or(json!([]));
                let len = d.as_array().map(|a| a.len()).unwrap_or(0);
                if len < 100 {
                    break;
                }
                end = d.as_array().and_then(|a| a.last()).and_then(|x| x.get(0)).map(crate::jsutil::js_string).unwrap_or_else(|| "undefined".into());
            }
            Ok::<Vec<String>, String>(pages)
        };
        let (b, y, o) = tokio::join!(bn, by, okx);
        let (b, y, o) = (b.ok(), y.ok(), o.ok());
        let mut texts: Vec<&str> = Vec::new();
        texts.extend(b.as_deref());
        texts.extend(y.as_deref());
        if let Some(o) = &o {
            texts.extend(o.iter().map(|s| s.as_str()));
        }
        j(core::public_oi(b.as_deref(), y.as_deref(), o.as_deref(), spot, since()), &texts)
    }
    async fn cz_markets(&self) -> R<()> {
        if self.markets_ok.load(Ordering::SeqCst) {
            return Ok(());
        }
        let _g = self.markets_lock.lock().await;
        if self.markets_ok.load(Ordering::SeqCst) {
            return Ok(());
        }
        let (ex, fut, spot) = tokio::join!(self.cz("exchanges", &[]), self.cz("future-markets", &[]), self.cz("spot-markets", &[]));
        let (ex, fut, spot) = (ex?, fut?, spot?);
        guard(self.core.lock().unwrap().set_markets(&ex, &fut, &spot), &[&ex, &fut, &spot])?;
        self.markets_ok.store(true, Ordering::SeqCst);
        Ok(())
    }
    async fn cz_history(&self, p: &str, symbols: &[String], extra: &[(&str, String)]) -> R<Vec<String>> {
        let mut out = Vec::new();
        for chunk in symbols.chunks(20) {
            let mut q: Vec<(&str, String)> = vec![("symbols", chunk.join(",")), ("interval", "1hour".into()), ("from", js_n((since() / 1000.0).floor())), ("to", js_n((now_ms() / 1000.0).floor()))];
            q.extend(extra.iter().cloned());
            out.push(self.cz(p, &q).await?);
        }
        Ok(out)
    }
    fn want(&self, is_spot: bool, ex: usize, coin: &str) -> R<Value> {
        guard(self.core.lock().unwrap().want(is_spot, ex, coin), &[]).map(|v| v.unwrap_or(Value::Null))
    }
    fn kind_text(is_spot: bool) -> String {
        l(if is_spot { "en103.main.coin.spot" } else { "en103.main.coin.futures" })
    }
    async fn cz_cvd(&self, coin: &str, is_spot: bool, ex: usize) -> R<Value> {
        self.cz_markets().await?;
        let sym = self.want(is_spot, ex, coin)?;
        if sym.is_null() {
            return Err(t("en103.main.coin.czNoMarket", &[("exchange", name_of(ex).into()), ("kind", Self::kind_text(is_spot)), ("coin", coin.into())]));
        }
        let h = self.cz_history("ohlcv-history", &[crate::jsutil::js_string(&sym)], &[]).await?;
        let texts: Vec<&str> = h.iter().map(|s| s.as_str()).collect();
        j(core::cz_cvd(&h, since()), &texts)
    }
    async fn cz_perps(&self, coin: &str) -> R<Vec<Value>> {
        self.cz_markets().await?;
        let v = guard(self.core.lock().unwrap().perps(coin), &[])?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }
    async fn hl_info(&self, body: Value) -> R<String> {
        let r = self.raw("POST", "https://api.hyperliquid.xyz/info", &[("content-type".into(), "application/json".into())], Some(body.to_string())).await?;
        if !r.ok {
            return Err(format!("Hyperliquid HTTP {}", r.status));
        }
        Ok(r.text)
    }
    async fn hl_spot_pair(&self, coin: &str) -> R<Value> {
        if !self.hl_ok.load(Ordering::SeqCst) {
            let _g = self.hl_lock.lock().await;
            if !self.hl_ok.load(Ordering::SeqCst) {
                let t = self.hl_info(json!({"type": "spotMeta"})).await?;
                guard(self.core.lock().unwrap().set_hl_meta(&t), &[&t])?;
                self.hl_ok.store(true, Ordering::SeqCst);
            }
        }
        let hit = guard(self.core.lock().unwrap().hl_pair(coin), &[])?;
        if !truthy(&hit) {
            return Err(t("en103.main.coin.hlNoSpot", &[("coin", coin.into())]));
        }
        Ok(hit)
    }
    async fn hl_spot_cvd(&self, coin: &str) -> R<Value> {
        let p = self.hl_spot_pair(coin).await?;
        let rows = self.hl_info(json!({"type": "candleSnapshot", "req": {"coin": p["name"], "interval": "1h", "startTime": num(since()), "endTime": num(now_ms())}})).await?;
        let pts = j(core::hl(&rows, false, since()), &[&rows])?;
        let pair = crate::jsutil::js_string(p.get("pair").unwrap_or(&Value::Null));
        if pts.as_array().is_none_or(|a| a.is_empty()) {
            return Err(t("en103.main.coin.hlEmpty", &[("pair", pair)]));
        }
        Ok(json!({"unit": "usd", "kind": "line", "points": pts, "source": t("en103.main.coin.hlSource", &[("pair", pair)])}))
    }

    // ---- the tab
    pub async fn load(self: &Arc<Self>, a: &Value) -> R<Value> {
        let coin = match a.get("coin") {
            None => "BTC".to_string(),
            Some(c) => crate::jsutil::js_string(c).to_uppercase(),
        };
        if !COINS.contains(&coin.as_str()) {
            return Err(l("en103.main.coin.unsupported"));
        }
        let k = format!("{coin}|{}", self.keyed());
        if let Some((at, data)) = self.cache.lock().unwrap().get(&k) {
            if now_ms() - at < 55e3 {
                return Ok(data.clone());
            }
        }
        let (job, first) = {
            let mut m = self.running.lock().unwrap();
            match m.get(&k) {
                Some(j) => (j.clone(), false),
                None => {
                    let j: Job = Arc::new(tokio::sync::OnceCell::new());
                    m.insert(k.clone(), j.clone());
                    (j, true)
                }
            }
        };
        let me = self.clone();
        let (c2, k2) = (coin.clone(), k.clone());
        let v = job.get_or_init(|| async move { me.fill(&c2, &k2).await }).await.clone();
        if first {
            self.running.lock().unwrap().remove(&k);
        }
        Ok(v)
    }
    async fn fill(&self, coin: &str, k: &str) -> Value {
        fn settle(r: R<Value>) -> Value {
            match r {
                Ok(Value::Object(m)) => {
                    let mut o = Map::new();
                    o.insert("ok".into(), json!(true));
                    o.extend(m);
                    Value::Object(o)
                }
                Ok(_) => json!({"ok": true}),
                Err(e) => json!({"ok": false, "error": e}),
            }
        }
        let (spot, fut, cb) = tokio::join!(self.binance_klines(coin, false), self.binance_klines(coin, true), self.coinbase_candles(coin));
        let spot_text = spot.as_ref().ok().cloned();
        let premium = match &cb {
            Err(e) => Err(e.clone()),
            Ok(c) => {
                let mut texts: Vec<&str> = c.iter().map(|s| s.as_str()).collect();
                texts.extend(spot_text.as_deref());
                j(core::premium(c, spot_text.as_deref(), since()), &texts).map(|pts| json!({"unit": "%", "kind": "bar", "points": pts, "source": "Coinbase − Binance"}))
            }
        };
        let cvd = |r: &R<String>, source: &str| -> R<Value> {
            let t = r.as_ref().map_err(|e| e.clone())?;
            j(core::bn_cvd(t), &[t]).map(|pts| json!({"unit": "usd", "kind": "line", "points": pts, "source": source}))
        };
        let mut series: Vec<(String, Value)> = vec![
            ("premium".into(), settle(premium)),
            ("bnFutCvd".into(), settle(cvd(&fut, "Binance USDT-M"))),
            ("bnSpotCvd".into(), settle(cvd(&spot, "Binance"))),
        ];
        series.push(("hlSpotCvd".into(), settle(self.hl_spot_cvd(coin).await)));
        if self.keyed() {
            let hit = self.cz_cache.lock().unwrap().get(coin).filter(|(at, _)| now_ms() - at < 300e3).map(|x| x.1.clone());
            if let Some(part) = hit {
                series.extend(part);
            } else {
                let at = now_ms();
                let perps = self.cz_perps(coin);
                let cb_cvd = self.cz_cvd(coin, true, 1);
                let hl_fut = self.cz_cvd(coin, false, 2);
                let (perps, cb_cvd, hl_fut) = tokio::join!(perps, cb_cvd, hl_fut);
                let perps: R<(Vec<String>, String)> = perps.map(|list| {
                    (list.iter().map(|x| crate::jsutil::js_string(x.get("symbol").unwrap_or(&Value::Null))).collect(), list.iter().map(|x| crate::jsutil::js_string(x.get("name").unwrap_or(&Value::Null))).collect::<Vec<_>>().join("·"))
                });
                let line = |r: R<Value>| r.map(|points| json!({"unit": "usd", "kind": "line", "points": points, "source": "Coinalyze"}));
                let conv = [("convert_to_usd", "true".to_string())];
                let oi = async {
                    let (syms, venues) = perps.clone()?;
                    let h = self.cz_history("open-interest-history", &syms, &conv).await?;
                    let texts: Vec<&str> = h.iter().map(|s| s.as_str()).collect();
                    let pts = j(core::sum(&h, "c", 1000.0, Some(since())), &texts)?;
                    Ok::<Value, String>(json!({"unit": "usd", "kind": "line", "points": pts, "source": format!("Coinalyze · {venues}")}))
                };
                let liq = async {
                    let (syms, venues) = perps.clone()?;
                    let h = self.cz_history("liquidation-history", &syms, &conv).await?;
                    let texts: Vec<&str> = h.iter().map(|s| s.as_str()).collect();
                    let pts = j(core::sum(&h, "s", 1000.0, Some(since())), &texts)?;
                    let down = j(core::sum(&h, "l", 1000.0, Some(since())), &texts)?;
                    Ok::<Value, String>(json!({"unit": "usd", "kind": "liq", "points": pts, "down": down, "source": t("en103.main.coin.liqSource", &[("venues", venues)])}))
                };
                let funding = async {
                    let (syms, venues) = perps.clone()?;
                    let h = self.cz_history("funding-rate-history", &syms, &[]).await?;
                    let texts: Vec<&str> = h.iter().map(|s| s.as_str()).collect();
                    let pts = j(core::funding_avg(&h, 1000.0, Some(since())), &texts)?;
                    Ok::<Value, String>(json!({"unit": "%", "kind": "bar", "points": pts, "source": t("en103.main.coin.fundSource", &[("venues", venues)])}))
                };
                let (oi, liq, funding) = tokio::join!(oi, liq, funding);
                let part: Vec<(String, Value)> = vec![
                    ("cbSpotCvd".into(), settle(line(cb_cvd))),
                    ("hlFutCvd".into(), settle(line(hl_fut))),
                    ("oi".into(), settle(oi)),
                    ("liq".into(), settle(liq)),
                    ("funding".into(), settle(funding)),
                ];
                // kept 5 min unless a card failed for another reason than "no market data"
                let bad = part.iter().any(|(_, v)| v["ok"] != json!(true) && !v["error"].as_str().unwrap_or("").contains("시장 자료가 없습니다"));
                if !bad {
                    self.cz_cache.lock().unwrap().insert(coin.to_string(), (at, part.clone()));
                } else {
                    self.cz_cache.lock().unwrap().remove(coin);
                }
                series.extend(part);
            }
        } else {
            let need = json!({"ok": false, "needKey": true});
            series.push(("cbSpotCvd".into(), need.clone()));
            series.push(("hlFutCvd".into(), need.clone()));
            series.push(("liq".into(), need));
            let oi = match &spot_text {
                // spotText resolves to null on a failed spot request: publicOi still runs
                s => self.public_oi(coin, s.as_deref()).await.map(|r| {
                    let venues = r.get("venues").and_then(|v| v.as_array()).map(|a| a.iter().map(crate::jsutil::js_string).collect::<Vec<_>>().join("+")).unwrap_or_default();
                    json!({"unit": "usd", "kind": "line", "points": r.get("rows").cloned().unwrap_or(Value::Null), "source": venues})
                }),
            };
            series.push(("oi".into(), settle(oi)));
            let funding = match self.get(&format!("https://fapi.binance.com/fapi/v1/fundingRate?symbol={coin}USDT&limit=30")).await {
                Ok(t) => j(core::funding_public(&t, since()), &[&t]).map(|pts| json!({"unit": "%", "kind": "bar", "points": pts, "source": l("en103.main.coin.bn8h")})),
                Err(e) => Err(e),
            };
            series.push(("funding".into(), settle(funding)));
        }
        let keyed = self.keyed();
        let mut s = Map::new();
        for (name, v) in series {
            s.insert(name, v);
        }
        let errs: Vec<String> = s.values().filter(|v| v["ok"] != json!(true)).filter_map(|v| v.get("error").filter(|e| truthy(e)).map(crate::jsutil::js_string)).collect();
        *self.last_error.lock().unwrap() = errs.first().cloned().unwrap_or_default();
        if keyed && errs.is_empty() {
            *self.last_ok.lock().unwrap() = now_ms();
        }
        let out = json!({"coin": coin, "from": num(since()), "to": num(hour(now_ms())), "keyed": keyed, "series": s});
        self.cache.lock().unwrap().insert(k.to_string(), (now_ms(), out.clone()));
        out
    }

    // ---- chart layers
    fn need(from: f64, g: f64) -> f64 {
        (((now_ms() / 1000.0 - from) / g).ceil() + 1.0).min(HIST_CAP).max(2.0)
    }
    async fn cz_range(&self, p: &str, symbols: &[String], g: f64, n: f64, extra: &[(&str, String)]) -> R<Vec<String>> {
        let to = (now_ms() / 1000.0).floor();
        let from = to - n * g;
        let mut out = Vec::new();
        for chunk in symbols.chunks(20) {
            let mut q: Vec<(&str, String)> = vec![("symbols", chunk.join(",")), ("interval", cz_code(g)), ("from", js_n(from)), ("to", js_n(to))];
            q.extend(extra.iter().cloned());
            out.push(self.cz(p, &q).await?);
        }
        Ok(out)
    }
    async fn bn_fut(&self, coin: &str, make: impl Fn(&str) -> String) -> R<String> {
        let known = self.fsym.lock().unwrap().get(coin).cloned();
        let tried = match known {
            Some(s) => vec![s],
            None => vec![format!("{coin}USDT"), format!("1000{coin}USDT")],
        };
        for sym in tried {
            match self.get(&make(&sym)).await {
                Ok(r) => {
                    self.fsym.lock().unwrap().insert(coin.to_string(), sym);
                    return Ok(r);
                }
                Err(e) => {
                    if !e.contains("HTTP 400") {
                        return Err(e);
                    }
                }
            }
        }
        Err(t("en103.main.coin.bnNoFut", &[("coin", coin.into())]))
    }
    async fn bn_k(&self, coin: &str, fut: bool, g: f64, n: f64) -> R<String> {
        let code = bn_code(g);
        if fut {
            let lim = js_n(n.min(1500.0));
            return self.bn_fut(coin, |sym| format!("https://fapi.binance.com/fapi/v1/klines?symbol={sym}&interval={code}&limit={lim}")).await;
        }
        self.get(&format!("https://data-api.binance.vision/api/v3/klines?symbol={coin}USDT&interval={code}&limit={}", js_n(n.min(1000.0))))
            .await
            .map_err(|e| if e.contains("HTTP 400") { t("en103.main.coin.bnNoSpot", &[("coin", coin.into())]) } else { e })
    }
    async fn hist_one(&self, coin: &str, series: &str, sec: f64, from: f64) -> R<Value> {
        let cz_series = matches!(series, "cbSpotCvd" | "hlFutCvd" | "liq");
        if cz_series && !self.keyed() {
            return Ok(json!({"ok": false, "needKey": true}));
        }
        match series {
            "bnFutCvd" | "bnSpotCvd" => {
                let g = gran(sec, &GR_BN);
                let fut = series == "bnFutCvd";
                let t = self.bn_k(coin, fut, g, Self::need(from, g)).await?;
                let pts = j(core::chart_flow(&t), &[&t])?;
                Ok(json!({"kind": "flow", "gran": num(g), "points": pts, "source": if fut { "Binance USDT-M".to_string() } else { l("en103.main.coin.bnSpot") }}))
            }
            "premium" => {
                let g = gran(sec, &GR_CB);
                let n = Self::need(from, g).min(1000.0);
                let end = (now_ms() / 1000.0 / g).floor() * g + g;
                let mut pages = Vec::new();
                let (mut to, mut left) = (end, n);
                while left > 0.0 {
                    let fr = to - left.min(300.0) * g;
                    let t = self.get(&format!("https://api.exchange.coinbase.com/products/{coin}-USD/candles?granularity={}&start={}&end={}", js_n(g), iso(fr * 1000.0), iso(to * 1000.0))).await?;
                    guard(core::check_page(&t, true), &[&t])?;
                    pages.push(t);
                    to -= 300.0 * g;
                    left -= 300.0;
                }
                let bn = self.bn_k(coin, false, g, n).await?;
                let mut texts: Vec<&str> = pages.iter().map(|s| s.as_str()).collect();
                texts.push(&bn);
                let pts = j(core::chart_premium(&pages, &bn), &texts)?;
                Ok(json!({"kind": "bar", "gran": num(g), "points": pts, "source": "Coinbase − Binance"}))
            }
            "hlSpotCvd" => {
                let g = gran(sec, &GR_HL);
                let p = self.hl_spot_pair(coin).await?;
                let n = Self::need(from, g);
                let rows = self.hl_info(json!({"type": "candleSnapshot", "req": {"coin": p["name"], "interval": bn_code(g), "startTime": num(now_ms() - n * g * 1000.0), "endTime": num(now_ms())}})).await?;
                let pts = j(core::hl(&rows, true, 0.0), &[&rows])?;
                Ok(json!({"kind": "flow", "gran": num(g), "points": pts, "source": format!("Hyperliquid {}", crate::jsutil::js_string(p.get("pair").unwrap_or(&Value::Null)))}))
            }
            "cbSpotCvd" | "hlFutCvd" => {
                self.cz_markets().await?;
                let (ex, is_spot) = if series == "cbSpotCvd" { (1, true) } else { (2, false) };
                let sym = self.want(is_spot, ex, coin)?;
                if sym.is_null() {
                    return Err(t("en103.main.coin.czNoMarket2", &[("exchange", name_of(ex).into()), ("kind", Self::kind_text(is_spot)), ("coin", coin.into())]));
                }
                let g = gran(sec, &GR_CZ);
                let h = self.cz_range("ohlcv-history", &[crate::jsutil::js_string(&sym)], g, Self::need(from, g), &[]).await?;
                let texts: Vec<&str> = h.iter().map(|s| s.as_str()).collect();
                let pts = j(core::cz_flow(&h), &texts)?;
                Ok(json!({"kind": "flow", "gran": num(g), "points": pts, "source": format!("Coinalyze · {}", name_of(ex))}))
            }
            "oi" | "liq" | "funding" => {
                if self.keyed() {
                    let p = self.cz_perps(coin).await?;
                    if p.is_empty() {
                        return Err(t("en103.main.coin.czNoPerp", &[("coin", coin.into())]));
                    }
                    let g = gran(sec, &GR_CZ);
                    let n = Self::need(from, g);
                    let syms: Vec<String> = p.iter().map(|x| crate::jsutil::js_string(x.get("symbol").unwrap_or(&Value::Null))).collect();
                    let venues = p.iter().map(|x| crate::jsutil::js_string(x.get("name").unwrap_or(&Value::Null))).collect::<Vec<_>>().join("·");
                    let conv = [("convert_to_usd", "true".to_string())];
                    if series == "oi" {
                        let h = self.cz_range("open-interest-history", &syms, g, n, &conv).await?;
                        let texts: Vec<&str> = h.iter().map(|s| s.as_str()).collect();
                        return Ok(json!({"kind": "level", "gran": num(g), "points": j(core::sum(&h, "c", 1.0, None), &texts)?, "source": format!("Coinalyze · {venues}")}));
                    }
                    if series == "liq" {
                        let h = self.cz_range("liquidation-history", &syms, g, n, &conv).await?;
                        let texts: Vec<&str> = h.iter().map(|s| s.as_str()).collect();
                        return Ok(json!({"kind": "liq", "gran": num(g), "points": j(core::sum(&h, "s", 1.0, None), &texts)?, "down": j(core::sum(&h, "l", 1.0, None), &texts)?, "source": format!("Coinalyze · {venues}")}));
                    }
                    let h = self.cz_range("funding-rate-history", &syms, g, n, &[]).await?;
                    let texts: Vec<&str> = h.iter().map(|s| s.as_str()).collect();
                    return Ok(json!({"kind": "bar", "fill": true, "gran": num(g), "points": j(core::funding_avg(&h, 1.0, None), &texts)?, "source": t("en103.main.coin.fundSource2", &[("venues", venues)])}));
                }
                if series == "oi" {
                    let g = gran(sec, &GR_BN_OI);
                    let (code, lim) = (bn_code(g), js_n(Self::need(from, g).min(500.0)));
                    let t = self.bn_fut(coin, |sym| format!("https://fapi.binance.com/futures/data/openInterestHist?symbol={sym}&period={code}&limit={lim}")).await?;
                    return Ok(json!({"kind": "level", "gran": num(g), "points": j(core::oi_chart(&t), &[&t])?, "source": l("en103.main.coin.bnOnly30")}));
                }
                if series == "funding" {
                    let lim = js_n((Self::need(from, 28800.0) + 1.0).min(1000.0));
                    let t = self.bn_fut(coin, |sym| format!("https://fapi.binance.com/fapi/v1/fundingRate?symbol={sym}&limit={lim}")).await?;
                    return Ok(json!({"kind": "bar", "fill": true, "gran": 28800, "points": j(core::funding_chart(&t), &[&t])?, "source": l("en103.main.coin.bn8hAvg")}));
                }
                Err(l("en103.main.coin.unknownItem"))
            }
            _ => Err(l("en103.main.coin.unknownItem")),
        }
    }
    pub async fn history(self: &Arc<Self>, a: &Value) -> R<Value> {
        let c = a.get("coin").cloned().unwrap_or(Value::Null);
        let coin = if truthy(&c) { crate::jsutil::js_string(&c).to_uppercase() } else { String::new() };
        let sv = super::crypto_backend::js_number(a.get("sec").unwrap_or(&Value::Null));
        let sv = if a.get("sec").is_none() { f64::NAN } else { sv };
        let sec = (if sv.is_nan() || sv == 0.0 { 3600.0 } else { sv }).floor().max(60.0);
        let fv = if a.get("from").is_none() { f64::NAN } else { super::crypto_backend::js_number(&a["from"]) };
        let from = (if fv.is_nan() || fv == 0.0 { 0.0 } else { fv }).floor();
        if !(2..=15).contains(&coin.len()) || !coin.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
            return Err(l("en103.main.coin.coinOnly"));
        }
        let series_v = a.get("series").cloned().unwrap_or(Value::Null);
        let series = if series_v.is_null() { String::new() } else { crate::jsutil::js_string(&series_v) };
        let keyed = self.keyed();
        let k = format!("{coin}|{series}|{}|{keyed}", js_n(sec));
        let is = |s: &str| series_v.as_str() == Some(s);
        let ttl = if is("cbSpotCvd") || is("hlFutCvd") || is("liq") || (keyed && (is("oi") || is("liq") || is("funding"))) { 180e3 } else { 60e3 };
        if let Some((at, hfrom, data)) = self.hist.lock().unwrap().get(&k) {
            if now_ms() - at < ttl && *hfrom <= from.max((now_ms() / 1000.0).floor() - HIST_CAP * sec) {
                return Ok(data.clone());
            }
        }
        let (job, first) = {
            let mut m = self.hist_run.lock().unwrap();
            match m.get(&k) {
                Some(j) => (j.clone(), false),
                None => {
                    let j: Job = Arc::new(tokio::sync::OnceCell::new());
                    m.insert(k.clone(), j.clone());
                    (j, true)
                }
            }
        };
        let me = self.clone();
        let (coin2, series2, k2) = (coin.clone(), if series_v.is_string() { series.clone() } else { "\u{0}".into() }, k.clone());
        let d = job
            .get_or_init(|| async move {
                let r = me.hist_one(&coin2, &series2, sec, from).await.and_then(|v| {
                    let empty = |x: Option<&Value>| x.and_then(|a| a.as_array()).is_none_or(|a| a.is_empty());
                    if !truthy(v.get("needKey").unwrap_or(&Value::Null)) && empty(v.get("points")) && empty(v.get("down")) {
                        return Err(l("en103.main.coin.emptyData"));
                    }
                    Ok(v)
                });
                let d = match r {
                    Ok(Value::Object(m)) => {
                        let mut o = Map::new();
                        o.insert("ok".into(), json!(!truthy(m.get("needKey").unwrap_or(&Value::Null))));
                        for (k, v) in m {
                            o.insert(k, v);
                        }
                        Value::Object(o)
                    }
                    Ok(v) => v,
                    Err(e) => json!({"ok": false, "error": e}),
                };
                let err = d.get("error").and_then(|e| e.as_str()).unwrap_or("");
                if d["ok"] == json!(true) || truthy(d.get("needKey").unwrap_or(&Value::Null)) || err.contains("시장") || err.contains("자료가 없습니다") || err.contains("지원하지") {
                    me.hist.lock().unwrap().insert(k2, (now_ms(), from, d.clone()));
                }
                d
            })
            .await
            .clone();
        if first {
            self.hist_run.lock().unwrap().remove(&k);
        }
        Ok(d)
    }
}

fn gran(sec: f64, list: &[f64]) -> f64 {
    list.iter().rev().find(|g| **g <= sec && sec % **g == 0.0).or_else(|| list.iter().rev().find(|g| **g <= sec)).copied().unwrap_or(list[0])
}
fn bn_code(g: f64) -> String {
    if g >= 86400.0 {
        "1d".into()
    } else if g >= 3600.0 {
        format!("{}h", js_n(g / 3600.0))
    } else {
        format!("{}m", js_n(g / 60.0))
    }
}
fn cz_code(g: f64) -> String {
    if g >= 86400.0 {
        "daily".into()
    } else if g >= 3600.0 {
        format!("{}hour", js_n(g / 3600.0))
    } else {
        format!("{}min", js_n(g / 60.0))
    }
}

pub fn service(ctx: &Ctx) -> Arc<CoinFlow> {
    SVC.get_or_init(|| Arc::new(CoinFlow::new(&ctx.user_data))).clone()
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let svc = service(ctx);
    for name in ["coinflow:data", "coinflow:status", "coinflow:configure", "coinflow:remove", "coinflow:history", "coinflow:queue"] {
        let svc = svc.clone();
        r.handle(name, move |c| {
            let svc = svc.clone();
            async move {
                let a = or_obj(arg(&c, 0));
                let r = match name {
                    "coinflow:data" => svc.load(&a).await,
                    "coinflow:status" => Ok(svc.status()),
                    "coinflow:configure" => svc.configure(&a),
                    "coinflow:remove" => svc.remove(),
                    "coinflow:history" => svc.history(&a).await,
                    _ => Ok(svc.queue()),
                };
                Ok(envelope(r))
            }
        });
    }
}
