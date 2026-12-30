//! Port of `broker-engine.cjs`: the REST + websocket engine of 한국투자(kis) · 키움(kiwoom) · LS(ls) · KB(kb), and the
//! base of the Meritz engine (meritz_engine.rs adds `impl BrokerEngine` blocks for provider 'meritz', the JS subclass).
//! No IPC channels: broker_backend.rs owns the engines. `PROVIDERS`, `normalize_rows`, `parse_trade`, `kst_stamp`,
//! `kst_parts` are pub like the JS exports.
//!
//! The JS EventEmitter 'stream' event is `on_stream(listener)`. The request queue (`this.queue` promise chain) is a FIFO
//! tokio mutex; `tokenPending` / `pendingCandles` are shared futures. Timers (reconnect backoff 1.5 s doubling to 24 s,
//! KB poll 3 s, LS ping 30 s, connect timeout 20 s) are tokio tasks aborted by `stop()`.
//!
//! Differences:
//! - Errors are message strings (the JS `status` field of a thrown Error is never read by the callers).
//! - ws `error` then `close` for a failed connect / dropped connection is one step here: lastError is set, then the
//!   'disconnected' state event and the reconnect timer, as in JS. A 20 s connect timeout ends the same way (ws emits
//!   `error` on terminate of a connecting socket, so lastError is the generic socket error text there too).
//! - `stop()` drops the socket (the JS sends a close frame first).
//! - `PROVIDERS` texts are localized when read (the JS evaluates them once at module load).
use super::broker_common::{self as bc, g, n, nn, num, or, s, truthy, BoxFut, Clock, Resp, StreamFn};
use super::main_locale::l;
use futures_util::future::{FutureExt as _, Shared};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex, Weak};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

pub type R<T> = Result<T, String>;
pub type SaveToken = Arc<dyn Fn(Value) -> R<()> + Send + Sync>;
type SharedR<T> = Shared<BoxFut<R<T>>>;

pub const IDS: [&str; 6] = ["meritz", "daishin", "kis", "kiwoom", "ls", "kb"];
/// `PROVIDERS[id]` (insertion order of the JS object = `IDS`)
pub fn provider_info(id: &str) -> Option<Value> {
    let k = |x: &str| json!(l(x));
    Some(match id {
        "meritz" => json!({"name": k("ui.31e3c8ac23f9"), "url": "https://openapi.imeritz.com/", "guideUrl": "https://github.com/meritz-securities/open-api-studio", "markets": k("ui.34df162705a1"), "stream": "WebSocket", "note": k("ui.ceb9914d5be1")}),
        "daishin" => json!({"name": k("ui.2fa5cc10ab64"), "url": "https://money2.daishin.com/E5/WTS/Customer/GuideTrading/DW_CybosPlus_Page.aspx?m=9508&p=8812&v=8632", "markets": k("ui.34df162705a1"), "stream": "Windows COM", "note": k("ui.937ae97139fd")}),
        "kis" => json!({"name": k("ui.e0d5b0d362bd"), "url": "https://apiportal.koreainvestment.com/", "markets": k("ui.0541b0e384e2"), "stream": "WebSocket", "note": k("ui.fe05a43751e5")}),
        "kiwoom" => json!({"name": k("ui.44ede0465026"), "url": "https://openapi.kiwoom.com/", "markets": k("ui.0541b0e384e2"), "stream": "WebSocket", "note": k("ui.bb71d8069cd9")}),
        "ls" => json!({"name": k("ui.d7b8ca5b1613"), "url": "https://openapi.ls-sec.co.kr/", "markets": k("ui.34df162705a1"), "stream": "WebSocket", "note": k("ui.04a0b98f0f7f")}),
        "kb" => json!({"name": k("ui.8a491c34bbb3"), "url": "https://openapi.kbsec.com/", "markets": k("ui.34df162705a1"), "stream": k("ui.94f02ab12dbd"), "note": k("ui.4dea1a885cc2")}),
        _ => return None,
    })
}
pub fn is_provider(id: &str) -> bool {
    IDS.contains(&id)
}
/// `PROVIDERS[p].name`
pub fn name_of(id: &str) -> String {
    provider_info(id).and_then(|v| v["name"].as_str().map(String::from)).unwrap_or_default()
}

/// `abs(v) = Math.abs(Number(String(v ?? '').replace(/,/g, '')))`
pub fn abs(v: Option<&Value>) -> f64 {
    let t = match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => bc::s(Some(x)),
    };
    n(Some(&Value::String(t.replace(',', "")))).abs()
}
fn pad6(t: String) -> String {
    let len = crate::jsutil::len16(&t);
    if len >= 6 {
        t
    } else {
        format!("{}{t}", "0".repeat(6 - len))
    }
}
fn all_digits(t: &str, len: usize) -> bool {
    t.len() == len && t.bytes().all(|b| b.is_ascii_digit())
}
/// `kstStamp(date, time='000000')`: `time` None = undefined (default)
pub fn kst_stamp(date: Option<&Value>, time: Option<&Value>) -> R<String> {
    let d = s(date).replace('-', "");
    let t = pad6(match time {
        None => "000000".to_string(),
        Some(v) => s(Some(v)),
    });
    if !all_digits(&d, 8) || !all_digits(&t, 6) {
        return Err(l("ui.3e117910d0ae"));
    }
    let iso = format!("{}-{}-{}T{}:{}:{}+09:00", &d[0..4], &d[4..6], &d[6..8], &t[0..2], &t[2..4], &t[4..6]);
    if !bc::parse_date(&iso).is_finite() {
        return Err(l("ui.9e95c177e860"));
    }
    Ok(iso)
}
pub fn kst_stamp_s(date: &str, time: &str) -> R<String> {
    kst_stamp(Some(&json!(date)), Some(&json!(time)))
}
/// `kstParts(ms)` -> {date, time}
pub fn kst_parts(ms: f64) -> R<Value> {
    let (d, t) = bc::kst_parts(ms)?;
    Ok(json!({"date": d, "time": t}))
}
fn kst_date(ms: f64) -> R<String> {
    Ok(bc::kst_parts(ms)?.0)
}
fn candle(stamp: &str, open: Option<&Value>, high: Option<&Value>, low: Option<&Value>, close: Option<&Value>, volume: Option<&Value>, minute: bool) -> R<Value> {
    let f = |v| crate::jsutil::js_num(abs(v));
    Ok(json!({"timestamp": bc::iso(bc::parse_date(stamp) + if minute { 60000.0 } else { 0.0 })?, "openPrice": f(open), "highPrice": f(high), "lowPrice": f(low), "closePrice": f(close), "volume": f(volume), "currency": "KRW"}))
}
fn cnum(c: &Value, k: &str) -> f64 {
    n(c.get(k))
}
fn valid(c: &Value) -> bool {
    ["openPrice", "highPrice", "lowPrice", "closePrice", "volume"].iter().all(|k| cnum(c, k).is_finite())
        && cnum(c, "closePrice") > 0.0
        && cnum(c, "highPrice") >= cnum(c, "openPrice").max(cnum(c, "closePrice"))
        && cnum(c, "lowPrice") <= cnum(c, "openPrice").min(cnum(c, "closePrice"))
}
fn rows_of(v: Option<&Value>) -> R<Vec<Value>> {
    match v {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(x) if !truthy(Some(x)) => Ok(vec![]),
        Some(_) => Err("rows.map is not a function".into()),
    }
}
fn read<'a>(r: &'a Value, k: &str) -> R<Option<&'a Value>> {
    match r {
        Value::Null => Err(format!("Cannot read properties of null (reading '{k}')")),
        Value::Object(m) => Ok(m.get(k)),
        _ => Ok(None),
    }
}
/// `[...new Map(rows.filter(valid).map(c=>[c.timestamp,c])).values()].sort(by Date.parse)`
pub fn dedupe_sort(rows: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<(String, Value)> = vec![];
    for c in rows.into_iter().filter(valid) {
        let ts = s(c.get("timestamp"));
        match out.iter_mut().find(|(k, _)| *k == ts) {
            Some(x) => x.1 = c,
            None => out.push((ts, c)),
        }
    }
    let mut v: Vec<Value> = out.into_iter().map(|x| x.1).collect();
    v.sort_by(|a, b| bc::parse_v(a.get("timestamp")).partial_cmp(&bc::parse_v(b.get("timestamp"))).unwrap_or(std::cmp::Ordering::Equal));
    v
}
fn kb_find(o: &Value) -> Option<Vec<Value>> {
    if let Value::Array(a) = o {
        if a.iter().any(|r| truthy(Some(r)) && truthy(r.get("dt")) && r.get("cls_prc_p2").is_some()) {
            return Some(a.clone());
        }
    }
    match o {
        Value::Array(a) => a.iter().find_map(kb_find),
        Value::Object(m) => m.values().find_map(kb_find),
        _ => None,
    }
}
/// `normalizeRows(provider, data, interval)`
pub fn normalize_rows(provider: &str, data: &Value, interval: &str) -> R<Vec<Value>> {
    let minute = interval == "1m";
    let mut rows: Option<Vec<Value>> = None;
    if provider == "kis" {
        let mut v = vec![];
        for r in rows_of(read(data, "output2")?)? {
            let d = read(&r, "stck_bsop_date")?;
            let t = or(r.get("stck_cntg_hour"), Some(&json!("000000"))).cloned();
            v.push(candle(&kst_stamp(d, t.as_ref())?, r.get("stck_oprc"), r.get("stck_hgpr"), r.get("stck_lwpr"), nn(r.get("stck_prpr"), r.get("stck_clpr")), nn(r.get("cntg_vol"), r.get("acml_vol")), minute)?);
        }
        rows = Some(v);
    }
    if provider == "kiwoom" {
        let mut v = vec![];
        for r in rows_of(read(data, if minute { "stk_min_pole_chart_qry" } else { "stk_dt_pole_chart_qry" })?)? {
            let t = s(or(read(&r, "cntr_tm")?, r.get("dt")));
            let d = crate::jsutil::slice16(&t, 8);
            let tm = if minute { slice_range(&t, 8, 14) } else { "000000".to_string() };
            v.push(candle(&kst_stamp(Some(&json!(d)), Some(&json!(tm)))?, r.get("open_pric"), r.get("high_pric"), r.get("low_pric"), r.get("cur_prc"), r.get("trde_qty"), minute)?);
        }
        rows = Some(v);
    }
    if provider == "ls" {
        let tr = if minute { "t8412" } else { "t8410" };
        let mut v = vec![];
        for r in rows_of(read(data, &format!("{tr}OutBlock1"))?)? {
            let d = read(&r, "date")?;
            let t = or(r.get("time"), Some(&json!("000000"))).cloned();
            v.push(candle(&kst_stamp(d, t.as_ref())?, r.get("open"), r.get("high"), r.get("low"), r.get("close"), r.get("jdiff_vol"), minute)?);
        }
        rows = Some(v);
    }
    if provider == "kb" {
        let body = read(data, "dataBody")?.cloned().unwrap_or(Value::Null);
        let mut v = vec![];
        for r in kb_find(&body).unwrap_or_default() {
            let zero = json!("000000");
            let dt = read(&r, "dt")?;
            let tmv = if minute { r.get("tm") } else { Some(&zero) };
            v.push(candle(&kst_stamp(dt, tmv)?, r.get("opn_prc_p2"), r.get("hgh_prc_p2"), r.get("lw_prc_p2"), r.get("cls_prc_p2"), r.get("vlm"), minute)?);
        }
        rows = Some(v);
    }
    let Some(rows) = rows else { return Err(l("ui.76b8448bc52e")) };
    Ok(dedupe_sort(rows))
}
/// `str.slice(a, b)` in UTF-16 units
pub fn slice_range(t: &str, a: usize, b: usize) -> String {
    let u: Vec<u16> = t.encode_utf16().collect();
    let (a, b) = (a.min(u.len()), b.min(u.len()));
    if a >= b {
        return String::new();
    }
    String::from_utf16_lossy(&u[a..b])
}
fn tick(symbol: Value, price: f64, volume: f64, timestamp: String) -> Value {
    json!({"symbol": symbol, "price": num(price), "volume": num(volume), "timestamp": timestamp})
}
/// `parseTrade(provider, message, now)`: message is a string or an already parsed value.
pub fn parse_trade(provider: &str, message: &Value, now: f64) -> R<Vec<Value>> {
    if provider == "kis" {
        let Value::String(m) = message else { return Ok(vec![]) };
        if !m.starts_with("0|") {
            return Ok(vec![]);
        }
        let fields: Vec<&str> = m.split('|').collect();
        if !matches!(fields.get(1), Some(&"H0STCNT0") | Some(&"H0NXCNT0")) {
            return Ok(vec![]);
        }
        let joined = if fields.len() > 3 { fields[3..].join("|") } else { String::new() };
        let values: Vec<&str> = joined.split('^').collect();
        let c = n(fields.get(2).map(|x| json!(x)).as_ref());
        let count = if c == 0.0 || c.is_nan() { 1.0 } else { c };
        let width = 47.0;
        if (values.len() as f64) < count * width {
            return Ok(vec![]);
        }
        let len = if count.is_finite() && count > 0.0 { count.trunc() as usize } else { 0 };
        let mut out = vec![];
        for i in 0..len {
            let v = &values[i * 47..((i + 1) * 47).min(values.len())];
            let at = |k: usize| v.get(k).map(|x| json!(x));
            let date = match v.get(33) {
                Some(x) if !x.is_empty() => json!(x),
                _ => json!(kst_date(now)?),
            };
            out.push(tick(json!(v[0]), abs(at(2).as_ref()), abs(at(12).as_ref()), kst_stamp(Some(&date), at(1).as_ref())?));
        }
        return Ok(out);
    }
    let data: Value = match message {
        Value::String(t) => match serde_json::from_str(t) {
            Ok(v) => v,
            Err(_) => return Ok(vec![]),
        },
        x => x.clone(),
    };
    if provider == "kiwoom" {
        let list = if g(Some(&data), "trnm") == Some(&json!("REAL")) { or(data.get("data"), None).cloned().unwrap_or(json!([])) } else { json!([]) };
        let Value::Array(list) = list else { return Err("(data.data || []).filter is not a function".into()) };
        let mut out = vec![];
        for r in list {
            if read(&r, "type")? != Some(&json!("0B")) {
                continue;
            }
            let vals = r.get("values");
            let sym = s(r.get("item"));
            let sym = sym.strip_suffix("_AL").or_else(|| sym.strip_suffix("_NX")).unwrap_or(&sym).to_string();
            out.push(tick(json!(sym), abs(g(vals, "10")), abs(g(vals, "15")), kst_stamp(Some(&json!(kst_date(now)?)), g(vals, "20"))?));
        }
        return Ok(out);
    }
    if provider == "ls" {
        let tr = g(g(Some(&data), "header"), "tr_cd");
        if tr == Some(&json!("S3_")) || tr == Some(&json!("K3_")) {
            let r = or(data.get("body"), None).cloned().unwrap_or(json!({}));
            let key = or(g(data.get("header"), "tr_key"), Some(&json!(""))).cloned().unwrap();
            let sym = if truthy(r.get("shcode")) { r["shcode"].clone() } else { json!(bc::trim(&s(Some(&key)))) };
            return Ok(vec![tick(sym, abs(r.get("price")), abs(r.get("cvolume")), kst_stamp(Some(&json!(kst_date(now)?)), r.get("chetime"))?)]);
        }
    }
    Ok(vec![])
}

// ---------------------------------------------------------------- the engine
pub(crate) struct St {
    pub symbols: Vec<Value>,
    pub generation: u64,
    pub retry: u32,
    pub state: String,
    pub last_error: String,
    pub received_ticks: u64,
    pub approval: Option<String>,
    /// reconnect / poll / ping / connect-timeout timers and the socket task
    pub tasks: Vec<JoinHandle<()>>,
    pub socket: bool,
}

pub struct BrokerEngine {
    pub provider: String,
    /// the decrypted profile (`{...stored, appKey, appSecret, accountNumber, token, kosdaq?}`)
    pub profile: Value,
    pub(crate) save_token: SaveToken,
    pub(crate) clock: Clock,
    pub(crate) token: Mutex<Option<Value>>,
    pub(crate) token_pending: Mutex<Option<SharedR<String>>>,
    /// the request queue; holds `nextAt`
    pub(crate) queue: tokio::sync::Mutex<f64>,
    pub(crate) cursors: Mutex<Vec<(String, Value)>>,
    pending: Mutex<Vec<(String, SharedR<Value>)>>,
    pub(crate) st: Mutex<St>,
    listeners: Mutex<Vec<StreamFn>>,
    pub(crate) me: Weak<BrokerEngine>,
}

/// `{data, headers}` of `json()` / `request()`
#[derive(Clone, Debug)]
pub struct Reply {
    pub data: Value,
    pub headers: Resp,
}
impl Reply {
    pub fn header(&self, k: &str) -> Option<String> {
        self.headers.header(k)
    }
}

impl BrokerEngine {
    /// `new BrokerEngine({provider, profile, saveToken, clock})` (MeritzEngine for provider 'meritz')
    pub fn new(provider: &str, profile: Value, save_token: SaveToken, clock: Option<Clock>) -> R<Arc<BrokerEngine>> {
        if !is_provider(provider) || provider == "daishin" {
            return Err(l("ui.76b8448bc52e"));
        }
        let token = profile.get("token").filter(|v| truthy(Some(v))).cloned();
        Ok(Arc::new_cyclic(|me| BrokerEngine {
            provider: provider.to_string(),
            profile,
            save_token,
            clock: clock.unwrap_or_else(bc::system_clock),
            token: Mutex::new(token),
            token_pending: Mutex::new(None),
            queue: tokio::sync::Mutex::new(0.0),
            cursors: Mutex::new(vec![]),
            pending: Mutex::new(vec![]),
            st: Mutex::new(St { symbols: vec![], generation: 0, retry: 0, state: "idle".into(), last_error: String::new(), received_ticks: 0, approval: None, tasks: vec![], socket: false }),
            listeners: Mutex::new(vec![]),
            me: me.clone(),
        }))
    }
    pub fn now(&self) -> f64 {
        (self.clock)()
    }
    pub fn me(&self) -> Arc<BrokerEngine> {
        self.me.upgrade().expect("engine alive")
    }
    pub fn p(&self, k: &str) -> Option<&Value> {
        self.profile.get(k)
    }
    pub fn ps(&self, k: &str) -> String {
        self.profile.get(k).filter(|v| truthy(Some(v))).map(|v| s(Some(v))).unwrap_or_default()
    }
    pub fn demo(&self) -> bool {
        truthy(self.p("demo"))
    }
    fn venue_krx(&self) -> bool {
        self.p("venue") == Some(&json!("krx"))
    }
    fn kosdaq_has(&self, symbol: &Value) -> bool {
        matches!(self.p("kosdaq"), Some(Value::Array(a)) if a.contains(symbol))
    }
    pub fn name(&self) -> String {
        name_of(&self.provider)
    }
    pub fn state(&self) -> String {
        self.st.lock().unwrap().state.clone()
    }
    pub fn last_error(&self) -> String {
        self.st.lock().unwrap().last_error.clone()
    }
    pub fn symbols(&self) -> Vec<Value> {
        self.st.lock().unwrap().symbols.clone()
    }
    pub fn received_ticks(&self) -> u64 {
        self.st.lock().unwrap().received_ticks
    }
    pub(crate) fn gen(&self) -> u64 {
        self.st.lock().unwrap().generation
    }
    pub fn on_stream(&self, f: StreamFn) {
        self.listeners.lock().unwrap().push(f);
    }
    pub(crate) fn emit(&self, payload: Value) {
        let ls: Vec<StreamFn> = self.listeners.lock().unwrap().clone();
        for f in ls {
            f(payload.clone());
        }
    }
    /// `this.token?.value`
    pub fn token_value(&self) -> Option<String> {
        self.token.lock().unwrap().as_ref().and_then(|t| t.get("value")).filter(|v| truthy(Some(v))).map(|v| s(Some(v)))
    }
    /// `get base()`
    pub fn base(&self) -> String {
        let demo = self.demo();
        match self.provider.as_str() {
            "meritz" => "https://openapi.imeritz.com:9443",
            "kis" => {
                if demo {
                    "https://openapivts.koreainvestment.com:29443"
                } else {
                    "https://openapi.koreainvestment.com:9443"
                }
            }
            "kiwoom" => {
                if demo {
                    "https://mockapi.kiwoom.com"
                } else {
                    "https://api.kiwoom.com"
                }
            }
            "ls" => "https://openapi.ls-sec.co.kr:8080",
            _ => "https://developer.kbsec.com:32484",
        }
        .to_string()
    }
    /// `redact(error)`
    pub fn redact(&self, text: &str) -> String {
        let approval = self.st.lock().unwrap().approval.clone();
        let t = bc::mask(text.to_string(), &[Some(self.ps("appKey")), Some(self.ps("appSecret")), self.token_value(), approval, Some(self.ps("accountNumber"))]);
        bc::slice16(&t, 400)
    }

    /// `json(url, options)`: fetch, parse, broker error codes. Body bytes and headers as given.
    pub async fn json(&self, url: &str, method: &str, headers: Vec<(String, String)>, body: Option<Vec<u8>>) -> R<Reply> {
        if self.provider == "meritz" {
            return self.meritz_json(url, method, headers, body).await;
        }
        let res = bc::fetch(method, url, headers, body, 15000).await?;
        let data = res.json().map_err(|_| format!("{}{}", self.name(), l("ui.ff5bfc0d8847")))?;
        let dh = read(&data, "dataHeader")?;
        let code = nn(nn(nn(read(&data, "return_code")?, read(&data, "rt_cd")?), g(dh, "resultCode")), g(dh, "code"));
        let code_ok = match code {
            None => true,
            Some(c) => ["0", "0000", "00000", "200", ""].contains(&s(Some(c)).as_str()),
        };
        if !res.ok() || !code_ok {
            let m = or(or(or(or(or(data.get("return_msg"), data.get("msg1")), data.get("rsp_msg")), g(dh, "resultMessage")), g(dh, "message")), None).cloned().unwrap_or_else(|| json!(l("ui.45fa907c5b98")));
            let message = bc::mask(bc::slice16(&s(Some(&m)), 240), &[Some(self.ps("appKey")), Some(self.ps("appSecret")), self.token_value()]);
            return Err(format!("{}: {message}", self.name()));
        }
        if self.provider == "ls" && truthy(data.get("rsp_cd")) && n(data.get("rsp_cd")) != 0.0 && n(data.get("rsp_cd")) != 1400.0 {
            let m = or(data.get("rsp_msg"), None).map(|v| s(Some(v))).unwrap_or_else(|| l("ui.88a60019ba27"));
            return Err(format!("{}{}", l("ui.01b5cf1fd60b"), self.redact(&m)));
        }
        Ok(Reply { data, headers: Resp { body: vec![], ..res } })
    }

    fn token_fresh(&self) -> Option<String> {
        let t = self.token.lock().unwrap().clone()?;
        if truthy(t.get("value")) && n(t.get("expiresAt")) > self.now() + 60000.0 {
            Some(s(t.get("value")))
        } else {
            None
        }
    }
    /// `accessToken()`
    pub async fn access_token(&self) -> R<String> {
        if let Some(v) = self.token_fresh() {
            return Ok(v);
        }
        let pending = self.token_pending.lock().unwrap().clone();
        if let Some(p) = pending {
            return p.await;
        }
        let me = self.me();
        let fut: BoxFut<R<String>> = if self.provider == "meritz" {
            if self.ps("appKey").is_empty() || self.ps("appSecret").is_empty() {
                return Err(l("ui.5d20a64fecda"));
            }
            Box::pin(async move { me.meritz_fetch_token().await })
        } else {
            if self.ps("appKey").is_empty() || self.ps("appSecret").is_empty() {
                return Err(format!("{}{}", self.name(), l("ui.14a80111f955")));
            }
            Box::pin(async move { me.fetch_token().await })
        };
        let shared = fut.shared();
        *self.token_pending.lock().unwrap() = Some(shared.clone());
        let r = shared.await;
        *self.token_pending.lock().unwrap() = None;
        r
    }
    pub(crate) async fn set_token(&self, value: Value, expires_at: f64) -> R<String> {
        let t = json!({"value": value, "expiresAt": num(expires_at)});
        *self.token.lock().unwrap() = Some(t.clone());
        (self.save_token)(t)?;
        Ok(s(Some(&value)))
    }
    async fn fetch_token(&self) -> R<String> {
        let p = self.provider.as_str();
        let (key, secret) = (self.ps("appKey"), self.ps("appSecret"));
        let (body, ctype) = match p {
            "kis" => (bc::stringify(&json!({"grant_type": "client_credentials", "appkey": key, "appsecret": secret})), "application/json"),
            "kiwoom" => (bc::stringify(&json!({"grant_type": "client_credentials", "appkey": key, "secretkey": secret})), "application/json"),
            "ls" => (bc::search_params(&[("grant_type".into(), "client_credentials".into()), ("appkey".into(), key), ("appsecretkey".into(), secret), ("scope".into(), "oob".into())]), "application/x-www-form-urlencoded"),
            _ => (bc::stringify(&json!({"dataHeader": {"ipAddr": "", "macAddr": ""}, "dataBody": {"grantType": "client_credentials", "appKey": key, "appSecret": secret}})), "application/json"),
        };
        let url = format!("{}{}", self.base(), if p == "kis" { "/oauth2/tokenP" } else { "/oauth2/token" });
        let r = self.json(&url, "POST", vec![("Content-Type".into(), ctype.into())], Some(body.into_bytes())).await?;
        let data = r.data;
        let d = if p == "kb" { or(data.get("dataBody"), Some(&data)).cloned().unwrap_or(Value::Null) } else { data };
        let value = or(or(read(&d, "access_token")?, d.get("accessToken")), d.get("token")).cloned();
        let Some(value) = value.filter(|v| truthy(Some(v))) else { return Err(format!("{}{}", self.name(), l("ui.460c034ab21b"))) };
        let expires_at = match d.get("expires_dt").filter(|v| truthy(Some(v))) {
            Some(Value::String(e)) => bc::parse_date(&kst_stamp(Some(&json!(slice_range(e, 0, 8))), Some(&json!(slice_range(e, 8, 14))))?),
            Some(_) => return Err("d.expires_dt.slice is not a function".into()),
            None => self.now() + n(or(or(d.get("expires_in"), d.get("expiresIn")), Some(&json!(3600)))) * 1000.0,
        };
        self.set_token(value, expires_at).await
    }

    /// `request(endpoint, {body, query, tr, continuation})` (`opts` is that object). Meritz: its own allowlisted GET.
    pub async fn request(&self, endpoint: &str, opts: &Value) -> R<Reply> {
        if self.provider == "meritz" {
            return self.meritz_request(endpoint, opts).await;
        }
        let token = self.access_token().await?;
        let p = self.provider.as_str();
        let mut q = self.queue.lock().await;
        let delay = *q - self.now();
        if delay > 0.0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay.ceil() as u64)).await;
        }
        *q = self.now()
            + match p {
                "ls" => 1100.0,
                "kiwoom" => {
                    if self.demo() {
                        1100.0
                    } else {
                        260.0
                    }
                }
                _ => {
                    if self.demo() {
                        600.0
                    } else {
                        120.0
                    }
                }
            };
        let tr = opts.get("tr").map(|v| s(Some(v))).unwrap_or_else(|| "undefined".into());
        let cont = opts.get("continuation").filter(|v| truthy(Some(v)));
        let cont_s = cont.map(|v| s(Some(v))).unwrap_or_default();
        let mut h: Vec<(String, String)> = vec![("Content-Type".into(), "application/json".into()), ("Authorization".into(), format!("Bearer {token}"))];
        let mut add = |k: &str, v: String| h.push((k.into(), v));
        match p {
            "kis" => {
                add("appkey", self.ps("appKey"));
                add("appsecret", self.ps("appSecret"));
                add("tr_id", tr);
                add("custtype", "P".into());
                add("tr_cont", cont_s);
            }
            "kiwoom" => {
                add("api-id", tr);
                add("cont-yn", if cont.is_some() { "Y" } else { "N" }.into());
                add("next-key", cont_s);
            }
            "ls" => {
                add("tr_cd", tr);
                add("tr_cont", if cont.is_some() { "Y" } else { "N" }.into());
                add("tr_cont_key", cont_s);
            }
            _ => add("appKey", self.ps("appKey")),
        }
        let url = bc::with_query(&format!("{}{endpoint}", self.base()), opts.get("query"));
        let body = opts.get("body").filter(|v| truthy(Some(v)));
        let r = self.json(&url, if body.is_some() { "POST" } else { "GET" }, h, body.map(|b| bc::stringify(b).into_bytes())).await;
        drop(q);
        r
    }

    /// `candles(req)`: one load per identical request at a time
    pub async fn candles(&self, req: &Value) -> R<Value> {
        let key = bc::stringify(&json!([req.get("symbol"), req.get("interval"), req.get("before"), req.get("adjusted")]));
        let existing = self.pending.lock().unwrap().iter().find(|(k, _)| *k == key).map(|x| x.1.clone());
        if let Some(t) = existing {
            return t.await;
        }
        let me = self.me();
        let r2 = req.clone();
        let fut: BoxFut<R<Value>> = Box::pin(async move { me.load_candles(&r2).await });
        let task = fut.shared();
        self.pending.lock().unwrap().push((key.clone(), task.clone()));
        let r = task.await;
        self.pending.lock().unwrap().retain(|(k, _)| *k != key);
        r
    }
    fn cursor(&self, key: &str) -> Option<Value> {
        self.cursors.lock().unwrap().iter().find(|(k, _)| k == key).map(|x| x.1.clone())
    }
    fn set_cursor(&self, key: String, v: Value) {
        let mut c = self.cursors.lock().unwrap();
        match c.iter_mut().find(|(k, _)| *k == key) {
            Some(x) => x.1 = v,
            None => c.push((key, v)),
        }
    }
    /// `loadCandles(req)`
    pub async fn load_candles(&self, req: &Value) -> R<Value> {
        if self.provider == "meritz" {
            return self.meritz_load_candles(req).await;
        }
        let symbol = s(Some(or(req.get("symbol"), Some(&json!(""))).unwrap())).to_uppercase();
        if !bc::is_kr_code(&symbol) {
            return Err(format!("{}{}", self.name(), l("ui.35470376f78e")));
        }
        let interval = req.get("interval").and_then(Value::as_str).filter(|i| *i == "1m" || *i == "1d").map(String::from);
        let before_v = req.get("before").filter(|v| truthy(Some(v)));
        let Some(interval) = interval else { return Err(l("ui.407e0e5f825c")) };
        if before_v.is_some() && !bc::parse_v(before_v).is_finite() {
            return Err(l("ui.407e0e5f825c"));
        }
        let minute = interval == "1m";
        let before = if before_v.is_some() { bc::parse_v(before_v) } else { f64::INFINITY };
        let p = self.provider.as_str();
        let anchor = if before.is_finite() { before - if minute { 60000.0 } else { 0.0 } } else { self.now() };
        let (at_date, at_time) = bc::kst_parts(anchor)?;
        let adjusted = req.get("adjusted") != Some(&Value::Bool(false));
        let before_key = before_v.map(|v| s(Some(v))).unwrap_or_else(|| "latest".into());
        let cursor_key = [symbol.clone(), interval.clone(), adjusted.to_string(), before_key].join("|");
        let continuation = self.cursor(&cursor_key);
        let sym = json!(symbol);
        let mut result: Option<Reply> = None;
        if p == "kis" {
            if minute && self.demo() {
                return Err(l("ui.0c1c5fa69b0f"));
            }
            let endpoint = if minute { "inquire-time-dailychartprice" } else { "inquire-daily-itemchartprice" };
            let mut q = Map::new();
            q.insert("FID_COND_MRKT_DIV_CODE".into(), json!(if self.demo() || self.venue_krx() { "J" } else { "UN" }));
            q.insert("FID_INPUT_ISCD".into(), sym.clone());
            if minute {
                q.insert("FID_INPUT_HOUR_1".into(), json!(at_time));
                q.insert("FID_INPUT_DATE_1".into(), json!(at_date));
                q.insert("FID_PW_DATA_INCU_YN".into(), json!("Y"));
                q.insert("FID_FAKE_TICK_INCU_YN".into(), json!("N"));
            } else {
                q.insert("FID_INPUT_DATE_1".into(), json!(kst_date(anchor - 366.0 * 86_400_000.0)?));
                q.insert("FID_INPUT_DATE_2".into(), json!(at_date));
                q.insert("FID_PERIOD_DIV_CODE".into(), json!("D"));
                q.insert("FID_ORG_ADJ_PRC".into(), json!(if req.get("adjusted") == Some(&Value::Bool(false)) { "1" } else { "0" }));
            }
            result = Some(self.request(&format!("/uapi/domestic-stock/v1/quotations/{endpoint}"), &json!({"query": q, "tr": if minute { "FHKST03010230" } else { "FHKST03010100" }})).await?);
        }
        if p == "kiwoom" {
            let mut next: Option<Value> = continuation.as_ref().and_then(|c| c.get("key").cloned());
            let mut previous: Option<Value>;
            for _seek in 0..12 {
                let mut body = Map::new();
                body.insert("stk_cd".into(), json!(format!("{symbol}{}", if !self.demo() && !self.venue_krx() { "_AL" } else { "" })));
                if minute {
                    body.insert("tic_scope".into(), json!("1"));
                }
                let base_dt = continuation.as_ref().and_then(|c| c.get("baseDate")).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(at_date));
                body.insert("base_dt".into(), base_dt);
                body.insert("upd_stkpc_tp".into(), json!(if req.get("adjusted") == Some(&Value::Bool(false)) { "0" } else { "1" }));
                let mut o = json!({"tr": if minute { "ka10080" } else { "ka10081" }, "body": body});
                if let Some(nx) = &next {
                    o["continuation"] = nx.clone();
                }
                let r = self.request("/api/dostk/chart", &o).await?;
                let rows = normalize_rows(p, &r.data, &interval)?;
                let stop = !before.is_finite() || rows.iter().any(|c| bc::parse_v(c.get("timestamp")) <= before) || rows.is_empty();
                let headers = r.clone();
                result = Some(r);
                if stop {
                    break;
                }
                previous = next.take();
                next = headers.header("next-key").map(Value::String);
                if headers.header("cont-yn").as_deref() != Some("Y") || !truthy(next.as_ref()) || next == previous {
                    break;
                }
            }
        }
        if p == "ls" {
            let tr = if minute { "t8412" } else { "t8410" };
            let cget = |k: &str| continuation.as_ref().and_then(|c| c.get(k)).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(""));
            let mut block = Map::new();
            block.insert("shcode".into(), sym.clone());
            block.insert("qrycnt".into(), json!(200));
            block.insert("sdate".into(), json!(""));
            block.insert("edate".into(), json!(at_date));
            block.insert("cts_date".into(), cget("date"));
            block.insert("comp_yn".into(), json!("N"));
            if minute {
                block.insert("ncnt".into(), json!(1));
                block.insert("stime".into(), json!(""));
                block.insert("etime".into(), json!(at_time));
                block.insert("cts_time".into(), cget("time"));
            } else {
                block.insert("gubun".into(), json!("2"));
                block.insert("sujung".into(), json!(if req.get("adjusted") == Some(&Value::Bool(false)) { "N" } else { "Y" }));
            }
            let mut b = Map::new();
            b.insert(format!("{tr}InBlock"), Value::Object(block));
            result = Some(self.request("/stock/chart", &json!({"tr": tr, "body": b})).await?);
        }
        if p == "kb" {
            let fin = before.is_finite();
            let body = json!({"dataHeader": {"ipAddr": "", "macAddr": ""}, "dataBody": {"info_ccd": if req.get("adjusted") == Some(&Value::Bool(false)) { "1" } else { "2" }, "mkt_clsf": if self.kosdaq_has(&sym) { "1" } else { "0" }, "chrt_clsf": if minute { "B" } else { "D" }, "minute_tck_indx": if minute { "1" } else { "" }, "is_cd": symbol, "inq_clsf": if fin { "1" } else { "2" }, "strt_dy": if fin { at_date.clone() } else { String::new() }, "inq_cnt": "200"}});
            result = Some(self.request("/api/v1/ivs11560", &json!({"body": body})).await?);
        }
        let result = result.ok_or_else(|| "Cannot read properties of undefined (reading 'data')".to_string())?;
        let all = normalize_rows(p, &result.data, &interval)?;
        let candles: Vec<Value> = all.iter().filter(|c| bc::parse_v(c.get("timestamp")) <= before).cloned().collect();
        let mut next_before = match candles.first() {
            Some(c) => Some(bc::iso(bc::parse_v(c.get("timestamp")) - 1.0)?),
            None => None,
        };
        let ck = |nb: &str| [symbol.clone(), interval.clone(), adjusted.to_string(), nb.to_string()].join("|");
        if p == "kiwoom" {
            let key = result.header("next-key");
            if result.header("cont-yn").as_deref() != Some("Y") || key.as_deref().unwrap_or("").is_empty() {
                next_before = None;
            }
            if let Some(nb) = &next_before {
                let base = continuation.as_ref().and_then(|c| c.get("baseDate")).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(at_date));
                self.set_cursor(ck(nb), json!({"key": key, "baseDate": base}));
            }
        }
        if p == "ls" {
            let ob = format!("{}OutBlock", if minute { "t8412" } else { "t8410" });
            let block = or(result.data.get(&ob), None).cloned().unwrap_or(json!({}));
            let cts = or(block.get("cts_date"), Some(&json!(""))).cloned().unwrap();
            if bc::trim(&s(Some(&cts))).is_empty() {
                next_before = None;
            }
            if let Some(nb) = &next_before {
                self.set_cursor(ck(nb), json!({"date": block.get("cts_date"), "time": or(block.get("cts_time"), Some(&json!(""))).cloned()}));
            }
        }
        if p == "kb" && minute {
            next_before = None;
        }
        if before.is_finite() && !all.is_empty() && candles.is_empty() {
            return Err(l("ui.eb2c47ad9474"));
        }
        {
            let mut c = self.cursors.lock().unwrap();
            while c.len() > 512 {
                c.remove(0);
            }
        }
        Ok(json!({"candles": candles, "nextBefore": next_before, "provider": p}))
    }

    // ------------------------------------------------------------ realtime
    /// `stateEvent(state, error)`
    pub fn state_event(&self, state: &str, error: &str) {
        let error = self.redact(error);
        {
            let mut st = self.st.lock().unwrap();
            st.state = state.to_string();
            st.last_error = error.clone();
        }
        self.emit(json!({"type": "state", "state": state, "error": error, "provider": self.provider}));
    }
    /// `stop()`
    pub fn stop(&self) {
        let mut st = self.st.lock().unwrap();
        st.generation += 1;
        for t in st.tasks.drain(..) {
            t.abort();
        }
        st.socket = false;
        st.state = "idle".into();
    }
    /// `subscribe(symbols)`
    pub fn subscribe(&self, symbols: &[Value]) {
        let mut next: Vec<Value> = vec![];
        for x in symbols {
            if !next.iter().any(|y| bc_same(y, x)) {
                next.push(x.clone());
            }
        }
        next.retain(|x| bc::is_kr_code(&s(Some(x))));
        next.sort_by(|a, b| js_cmp(&s(Some(a)), &s(Some(b))));
        next.truncate(10);
        {
            let st = self.st.lock().unwrap();
            if bc::stringify(&Value::Array(next.clone())) == bc::stringify(&Value::Array(st.symbols.clone())) && ["connecting", "connected", "polling"].contains(&st.state.as_str()) {
                return;
            }
        }
        self.stop();
        let empty = next.is_empty();
        self.st.lock().unwrap().symbols = next;
        if empty {
            self.state_event("idle", "");
            return;
        }
        self.begin_connect();
    }
    /// `void this.connect()`: the synchronous part (generation, 'connecting') runs now, the rest in a task
    pub(crate) fn begin_connect(&self) {
        let g0 = self.gen();
        self.state_event("connecting", "");
        let me = self.me();
        let h = tokio::spawn(async move {
            if me.provider == "meritz" {
                me.meritz_connect(g0).await
            } else {
                me.connect(g0).await
            }
        });
        self.add_task(h);
    }
    /// `setTimeout(()=>void this.connect(), delay_ms)`
    pub(crate) fn spawn_connect(&self, delay_ms: Option<u64>) {
        let me = self.me();
        let h = tokio::spawn(async move {
            if let Some(d) = delay_ms {
                tokio::time::sleep(std::time::Duration::from_millis(d)).await;
            }
            me.begin_connect();
        });
        self.add_task(h);
    }
    pub(crate) fn add_task(&self, h: JoinHandle<()>) {
        let mut st = self.st.lock().unwrap();
        st.tasks.retain(|t| !t.is_finished());
        st.tasks.push(h);
    }
    pub(crate) fn backoff(&self) -> u64 {
        let mut st = self.st.lock().unwrap();
        let r = st.retry.min(4);
        st.retry += 1;
        (1500u64 * 2u64.pow(r)).min(30000)
    }
    fn ws_url(&self) -> String {
        match self.provider.as_str() {
            "kis" => format!("ws://ops.koreainvestment.com:{}", if self.demo() { "31000" } else { "21000" }),
            "kiwoom" => format!("wss://{}.kiwoom.com:10000/api/dostk/websocket", if self.demo() { "mockapi" } else { "api" }),
            _ => "wss://openapi.ls-sec.co.kr:9443/websocket".into(),
        }
    }
    async fn connect(&self, g0: u64) {
        let r: R<()> = async {
            let token = self.access_token().await?;
            if g0 != self.gen() {
                return Ok(());
            }
            if self.provider == "kb" {
                self.state_event("polling", "");
                let me = self.me();
                let h = tokio::spawn(async move {
                    let mut iv = tokio::time::interval(std::time::Duration::from_millis(3000));
                    iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        iv.tick().await;
                        if g0 != me.gen() {
                            return;
                        }
                        let res: R<()> = async {
                            for symbol in me.symbols() {
                                if g0 != me.gen() {
                                    break;
                                }
                                me.candles(&json!({"symbol": symbol, "interval": "1m", "adjusted": true})).await?;
                            }
                            Ok(())
                        }
                        .await;
                        match res {
                            Ok(()) => {
                                if g0 == me.gen() {
                                    me.emit(json!({"type": "resync", "provider": "kb"}));
                                }
                            }
                            Err(e) => me.state_event("polling", &e),
                        }
                    }
                });
                self.add_task(h);
                return Ok(());
            }
            let mut approval = String::new();
            if self.provider == "kis" {
                let body = bc::stringify(&json!({"grant_type": "client_credentials", "appkey": self.ps("appKey"), "secretkey": self.ps("appSecret")}));
                let r = self.json(&format!("{}/oauth2/Approval", self.base()), "POST", vec![("Content-Type".into(), "application/json".into())], Some(body.into_bytes())).await?;
                let a = r.data.get("approval_key").cloned();
                self.st.lock().unwrap().approval = a.as_ref().filter(|v| truthy(Some(v))).map(|v| s(Some(v)));
                if !truthy(a.as_ref()) {
                    return Err(l("ui.10cbfd593af8"));
                }
                approval = s(a.as_ref());
            }
            if g0 != self.gen() {
                return Ok(());
            }
            let me = self.me();
            let url = self.ws_url();
            self.st.lock().unwrap().socket = true;
            let h = tokio::spawn(async move { me.socket(g0, url, token, approval).await });
            self.add_task(h);
            Ok(())
        }
        .await;
        if let Err(e) = r {
            if g0 != self.gen() {
                return;
            }
            self.state_event("error", &e);
            let d = self.backoff();
            self.spawn_connect(Some(d));
        }
    }
    fn subscriptions(&self, token: &str, approval: &str) -> Vec<Value> {
        let real_integrated = !self.demo() && !self.venue_krx();
        let symbols = self.symbols();
        let mut out = vec![];
        if self.provider == "kiwoom" {
            let items: Vec<Value> = symbols.iter().map(|x| json!(format!("{}{}", s(Some(x)), if real_integrated { "_AL" } else { "" }))).collect();
            out.push(json!({"trnm": "REG", "grp_no": "1", "refresh": "0", "data": [{"item": items, "type": ["0B", "0w"]}]}));
            return out;
        }
        for symbol in symbols {
            if self.provider == "kis" {
                let mut trs = vec!["H0STCNT0"];
                if real_integrated {
                    trs.push("H0NXCNT0");
                }
                for tr in trs {
                    out.push(json!({"header": {"approval_key": approval, "custtype": "P", "tr_type": "1", "content-type": "utf-8"}, "body": {"input": {"tr_id": tr, "tr_key": symbol}}}));
                }
            } else {
                let k = self.kosdaq_has(&symbol);
                for tr in [if k { "K3_" } else { "S3_" }, if k { "KH_" } else { "PH_" }] {
                    out.push(json!({"header": {"token": token, "tr_type": "3"}, "body": {"tr_cd": tr, "tr_key": symbol}}));
                }
            }
        }
        out
    }
    /// the life of one socket (JS: `new WebSocket(url)` and its open / message / error / close handlers)
    pub(crate) async fn socket(self: Arc<Self>, g0: u64, url: String, token: String, approval: String) {
        let meritz = self.provider == "meritz";
        let conn = tokio::time::timeout(std::time::Duration::from_millis(20000), bc::ws_connect(&url)).await;
        let ws = match conn {
            Ok(Ok(ws)) => Some(ws),
            _ => None,
        };
        let Some(ws) = ws else {
            // ws: 'error' then 'close'
            if meritz || g0 == self.gen() {
                self.st.lock().unwrap().last_error = if meritz { l("ui.e3b63e1ea33e") } else { l("ui.6757cb48a5ae") };
            }
            self.on_close(g0);
            return;
        };
        let (mut sink, mut stream) = ws.split();
        if g0 != self.gen() {
            return;
        }
        // open
        let mut outgoing: Vec<Message> = vec![];
        if meritz {
            for symbol in self.symbols() {
                outgoing.push(Message::text(bc::stringify(&json!({"header": {"token": format!("Bearer {token}"), "tr_type": "1"}, "body": {"tr_cd": "ohhts_stck_cntg", "tr_key": symbol}}))));
            }
        } else {
            self.st.lock().unwrap().retry = 0;
            if self.provider == "kiwoom" {
                outgoing.push(Message::text(bc::stringify(&json!({"trnm": "LOGIN", "token": token}))));
            } else {
                for m in self.subscriptions(&token, &approval) {
                    outgoing.push(Message::text(bc::stringify(&m)));
                }
            }
        }
        for m in outgoing {
            if sink.send(m).await.is_err() {
                break;
            }
        }
        if meritz || self.provider != "kiwoom" {
            self.state_event("connected", "");
        }
        let ping_ls = self.provider == "ls";
        let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + std::time::Duration::from_millis(30000), std::time::Duration::from_millis(30000));
        loop {
            tokio::select! {
                _ = ping.tick(), if ping_ls => {
                    let _ = sink.send(Message::Ping(Vec::new().into())).await;
                }
                m = stream.next() => {
                    match m {
                        Some(Ok(Message::Text(t))) => {
                            let out = if meritz { self.meritz_message(g0, t.as_str()) } else { self.on_message(g0, t.as_str(), &token, &approval) };
                            for o in out { let _ = sink.send(o).await; }
                        }
                        Some(Ok(Message::Binary(b))) => {
                            let t = String::from_utf8_lossy(&b).into_owned();
                            let out = if meritz { self.meritz_message(g0, &t) } else { self.on_message(g0, &t, &token, &approval) };
                            for o in out { let _ = sink.send(o).await; }
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            self.on_close(g0);
                            return;
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) => {
                            if meritz || g0 == self.gen() {
                                self.st.lock().unwrap().last_error = if meritz { l("ui.e3b63e1ea33e") } else { l("ui.6757cb48a5ae") };
                            }
                            self.on_close(g0);
                            return;
                        }
                    }
                }
            }
        }
    }
    fn on_close(&self, g0: u64) {
        if g0 != self.gen() {
            return;
        }
        let le = {
            let mut st = self.st.lock().unwrap();
            st.socket = false;
            st.last_error.clone()
        };
        self.state_event("disconnected", &le);
        let d = self.backoff();
        self.spawn_connect(Some(d));
    }
    /// `ws.on('message')` of kis / kiwoom / ls. Returns frames to send back (PING echo, pong, subscriptions).
    fn on_message(&self, g0: u64, text: &str, token: &str, approval: &str) -> Vec<Message> {
        let mut out = vec![];
        if g0 != self.gen() {
            return out;
        }
        let r: R<()> = (|| {
            if text.starts_with('{') {
                let data: Value = serde_json::from_str(text).map_err(|_| super::market_common::json_parse_error(text))?;
                if data.get("trnm") == Some(&json!("PING")) {
                    out.push(Message::text(bc::stringify(&data)));
                }
                if g(data.get("header"), "tr_id") == Some(&json!("PINGPONG")) {
                    out.push(Message::Pong(text.as_bytes().to_vec().into()));
                }
                if data.get("trnm") == Some(&json!("LOGIN")) {
                    if n(data.get("return_code")) != 0.0 {
                        return Err(l("ui.b731352ca5cc"));
                    }
                    for m in self.subscriptions(token, approval) {
                        out.push(Message::text(bc::stringify(&m)));
                    }
                    self.state_event("connected", "");
                }
                if truthy(data.get("return_code")) && n(data.get("return_code")) != 0.0 {
                    return Err(s(Some(or(data.get("return_msg"), None).cloned().as_ref().unwrap_or(&json!(l("ui.4ffe0720de5d"))))));
                }
                let hr = g(data.get("header"), "rsp_cd");
                if g(data.get("body"), "rt_cd") == Some(&json!("1")) || (truthy(hr) && n(hr) != 0.0) {
                    let m = or(g(data.get("body"), "msg1"), g(data.get("header"), "rsp_msg")).cloned().unwrap_or(json!(l("ui.4ffe0720de5d")));
                    return Err(s(Some(&m)));
                }
            }
            let now = self.now();
            let symbols = self.symbols();
            for flow in super::broker_flow::parse_program(&json!(self.provider), Some(&json!(text)), now)? {
                if flow.get("symbol").is_some_and(|x| symbols.contains(x)) {
                    self.emit(json!({"type": "flow", "provider": self.provider, "data": flow}));
                }
            }
            for t in parse_trade(&self.provider, &json!(text), now)? {
                let price = n(t.get("price"));
                if price.is_finite() && price > 0.0 && t.get("symbol").is_some_and(|x| symbols.contains(x)) {
                    self.st.lock().unwrap().received_ticks += 1;
                    let topic = format!("trade:KR:{}", s(t.get("symbol")));
                    self.emit(json!({"type": "message", "provider": self.provider, "topic": topic, "data": t}));
                }
            }
            Ok(())
        })();
        if let Err(e) = r {
            self.state_event("error", &e);
        }
        out
    }
}

/// SameValueZero for Set de-duplication
pub fn bc_same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Null, Value::Null) => true,
        _ => false,
    }
}
/// default Array#sort comparison (UTF-16 code units)
pub fn js_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// The engine kinds broker-backend holds behind one name (`engines` Map values).
#[derive(Clone)]
pub enum AnyEngine {
    Broker(Arc<BrokerEngine>),
    Daishin(Arc<super::daishin_engine::DaishinEngine>),
    Free(Arc<super::free_engine::FreeEngine>),
}
impl AnyEngine {
    pub fn provider(&self) -> String {
        match self {
            AnyEngine::Broker(e) => e.provider.clone(),
            AnyEngine::Daishin(_) => "daishin".into(),
            AnyEngine::Free(_) => "free".into(),
        }
    }
    pub fn state(&self) -> String {
        match self {
            AnyEngine::Broker(e) => e.state(),
            AnyEngine::Daishin(e) => e.state(),
            AnyEngine::Free(e) => e.state(),
        }
    }
    pub fn stop(&self) {
        match self {
            AnyEngine::Broker(e) => e.stop(),
            AnyEngine::Daishin(e) => e.stop(),
            AnyEngine::Free(e) => e.stop(),
        }
    }
    /// `e.redact` exists (Daishin has none)
    pub fn redact(&self, text: &str) -> Option<String> {
        match self {
            AnyEngine::Broker(e) => Some(e.redact(text)),
            AnyEngine::Daishin(_) => None,
            AnyEngine::Free(e) => Some(e.redact(text)),
        }
    }
    pub async fn access_token(&self) -> R<String> {
        match self {
            AnyEngine::Broker(e) => e.access_token().await,
            AnyEngine::Daishin(e) => e.access_token().await,
            AnyEngine::Free(e) => Ok(e.access_token().await),
        }
    }
    pub async fn candles(&self, req: &Value) -> R<Value> {
        match self {
            AnyEngine::Broker(e) => e.candles(req).await,
            AnyEngine::Daishin(e) => e.candles(req).await,
            AnyEngine::Free(e) => e.candles(req).await.map_err(|x| x.message),
        }
    }
    pub fn subscribe(&self, symbols: &[Value]) -> R<()> {
        match self {
            AnyEngine::Broker(e) => {
                e.subscribe(symbols);
                Ok(())
            }
            AnyEngine::Daishin(e) => {
                e.subscribe(symbols);
                Ok(())
            }
            AnyEngine::Free(e) => e.subscribe(&symbols.iter().map(|x| s(Some(x))).collect::<Vec<_>>()).map_err(|x| x.message),
        }
    }
    pub fn on_stream(&self, f: StreamFn) {
        match self {
            AnyEngine::Broker(e) => e.on_stream(f),
            AnyEngine::Daishin(e) => e.on_stream(f),
            AnyEngine::Free(e) => e.on_stream(f),
        }
    }
    pub fn clock(&self) -> f64 {
        match self {
            AnyEngine::Broker(e) => e.now(),
            AnyEngine::Daishin(e) => e.now(),
            AnyEngine::Free(_) => bc::now(),
        }
    }
    pub fn profile(&self) -> Value {
        match self {
            AnyEngine::Broker(e) => e.profile.clone(),
            AnyEngine::Daishin(e) => e.profile.clone(),
            AnyEngine::Free(_) => json!({}),
        }
    }
}

impl super::free_engine::ChildEngine for AnyEngine {
    fn candles(&self, req: Value) -> super::free_engine::BoxFut<Result<Value, super::free_engine::EngineError>> {
        let me = self.clone();
        Box::pin(async move { AnyEngine::candles(&me, &req).await.map_err(super::free_engine::EngineError::new) })
    }
    fn subscribe(&self, symbols: Vec<String>) -> Result<(), super::free_engine::EngineError> {
        let v: Vec<Value> = symbols.into_iter().map(Value::String).collect();
        AnyEngine::subscribe(self, &v).map_err(super::free_engine::EngineError::new)
    }
    fn stop(&self) -> Result<(), super::free_engine::EngineError> {
        AnyEngine::stop(self);
        Ok(())
    }
    fn on_stream(&self, f: StreamFn) {
        AnyEngine::on_stream(self, f)
    }
}

/// `loadFlow(engine, req)` needs these of an engine.
impl super::broker_flow::FlowEngine for AnyEngine {
    fn provider(&self) -> String {
        AnyEngine::provider(self)
    }
    fn clock(&self) -> f64 {
        AnyEngine::clock(self)
    }
    fn demo(&self) -> bool {
        truthy(self.profile().get("demo"))
    }
    fn request<'a>(&'a self, path: &'a str, opts: Value) -> super::broker_flow::BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            match self {
                AnyEngine::Broker(e) => e.request(path, &opts).await.map(|r| json!({"data": r.data})),
                AnyEngine::Daishin(_) => Err("engine.request is not a function".into()),
                AnyEngine::Free(_) => Err("engine.request is not a function".into()),
            }
        })
    }
    fn flow<'a>(&'a self, req: Value) -> super::broker_flow::BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            match self {
                AnyEngine::Daishin(e) => e.flow(&req).await,
                _ => Err("engine.flow is not a function".into()),
            }
        })
    }
}

pub fn obj_of(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}
