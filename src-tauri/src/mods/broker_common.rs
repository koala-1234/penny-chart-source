//! Shared helpers of batch 10.6 part 1 (brokers): broker-engine / broker-backend / broker-orders / broker-executions /
//! broker-accounts / meritz-engine / daishin-engine. No IPC channels.
//!
//! - `fetch`: the JS `fetcher(url, {method, headers, body, signal: AbortSignal.timeout(ms)})` + `res.json()` / `res.ok` /
//!   `res.headers.get()`. Through reqwest (penny_core::http). Contract tests set `PENNY_BROKER_TEST_PROXY=http://127.0.0.1:N`:
//!   every request then goes to that local fake broker (`/__fwd`, original URL in `x-penny-url`), the same way the JS side's
//!   injected `fetcher` does. In the headless harness without that variable no request leaves the machine ("fetch failed").
//! - `ws_connect`: the JS `new WebSocket(url)` (ws package); with the test proxy it connects to `ws://127.0.0.1:N/__ws?u=..`.
//! - `ss`: Electron `safeStorage` (DPAPI through market_common::secure). `PENNY_BROKER_TEST_SAFESTORAGE=fake` makes it the
//!   reversible fake of the contract test ('FAKE'+text, base64), `=off` makes it unavailable.
//! - URL / URLSearchParams serialization, `toLocaleString('ko-KR')`, KST date parts, JS value helpers.
#![allow(dead_code)]
use penny_core::app_preferences::jsjson as js;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type StreamFn = super::free_engine::StreamFn;
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

static HARNESS: AtomicBool = AtomicBool::new(false);
/// Set by broker_backend::register in the headless harness: no real broker request is ever sent from it.
pub fn set_harness(v: bool) {
    HARNESS.store(v, Ordering::SeqCst);
}

/// `Date.now()` (frozen by `PENNY_FIXED_NOW_MS` in contract tests)
pub fn now() -> f64 {
    super::market_common::now_ms()
}
pub fn system_clock() -> Clock {
    Arc::new(now)
}

// ---------------------------------------------------------------- JS value helpers
pub fn truthy(v: Option<&Value>) -> bool {
    js::truthy(v)
}
/// `String(v)`; undefined (None) -> "undefined"
pub fn s(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(v) => js::to_js_string(v),
    }
}
/// `Number(v)`
pub fn n(v: Option<&Value>) -> f64 {
    js::to_number(v)
}
/// `v.key` (undefined unless an object)
pub fn g<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    v.and_then(|v| v.as_object()).and_then(|m| m.get(key))
}
/// `a || b` on values
pub fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if truthy(a) {
        a
    } else {
        b
    }
}
/// `a ?? b`
pub fn nn<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        None | Some(Value::Null) => b,
        x => x,
    }
}
/// JS number as JSON (integers print without ".0"; NaN/Infinity -> null like JSON.stringify)
pub fn num(f: f64) -> Value {
    super::hub_common::num(f)
}
/// `JSON.stringify(v)`
pub fn stringify(v: &Value) -> String {
    js::stringify(v, 0)
}
/// `JSON.stringify(v, null, 2)`
pub fn pretty(v: &Value) -> String {
    js::stringify(v, 2)
}
/// `s.trim()`
pub fn trim(t: &str) -> String {
    js::trim(t).to_string()
}
/// `s.slice(0, n)` in UTF-16 units
pub fn slice16(t: &str, max: usize) -> String {
    js::slice_utf16(t, max)
}
/// `str.split(secret).join(mask)` for every truthy secret
pub fn mask(mut text: String, secrets: &[Option<String>]) -> String {
    let m = super::main_locale::l("ui.a4d194fca9ed");
    for s in secrets.iter().flatten() {
        if !s.is_empty() {
            text = text.replace(s.as_str(), &m);
        }
    }
    text
}
/// `/^\d[0-9A-Z]{5}$/`
pub fn is_kr_code(t: &str) -> bool {
    super::free_engine::is_kr(t)
}
/// `new Date(ms).toISOString()`; Err = RangeError text
pub fn iso(ms: f64) -> Result<String, String> {
    super::hub_common::iso_opt(ms).ok_or_else(|| "Invalid time value".to_string())
}
/// `Date.parse(text)`
pub fn parse_date(t: &str) -> f64 {
    super::hub_common::parse_date(t)
}
/// `Date.parse(v)` for any JS value (String(v) first)
pub fn parse_v(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::String(t)) => parse_date(t),
        Some(Value::Number(x)) => {
            // Date.parse(String(number)): only year-like numbers parse
            parse_date(&js::to_js_string(&Value::Number(x.clone())))
        }
        Some(x) => parse_date(&js::to_js_string(x)),
    }
}
/// `{...a, ...b}` (b's keys override, original positions kept)
pub fn spread(a: &Value, extra: Vec<(&str, Value)>) -> Value {
    let mut m = match a {
        Value::Object(o) => o.clone(),
        _ => Map::new(),
    };
    for (k, v) in extra {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}
pub fn obj(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

/// KST date / time parts of an instant: `{date:'YYYYMMDD', time:'HHMMSS'}` (`kstParts`)
pub fn kst_parts(ms: f64) -> Result<(String, String), String> {
    let i = iso(ms + 9.0 * 3_600_000.0)?;
    Ok((i[0..10].replace('-', ""), i[11..19].replace(':', "")))
}
/// `new Date(ms+9h).toISOString().slice(0,10)` (YYYY-MM-DD)
pub fn kst_day(ms: f64) -> Result<String, String> {
    Ok(iso(ms + 9.0 * 3_600_000.0)?[0..10].to_string())
}

/// `n.toLocaleString('ko-KR')` (grouping with ',', at most 3 fraction digits)
pub fn ko(n: f64) -> String {
    if !n.is_finite() {
        return if n.is_nan() { "NaN".into() } else if n > 0.0 { "∞".into() } else { "-∞".into() };
    }
    let neg = n < 0.0;
    let r = (n.abs() * 1000.0).round() / 1000.0;
    let int = r.trunc();
    let mut frac = format!("{:.3}", r - int);
    frac = frac.trim_start_matches('0').trim_end_matches('0').to_string();
    if frac == "." {
        frac.clear();
    }
    let digits = format!("{:.0}", int);
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    format!("{}{}{}", if neg && (int != 0.0 || !frac.is_empty()) { "-" } else { "" }, out, frac)
}

// ---------------------------------------------------------------- URL
/// application/x-www-form-urlencoded byte serializer (URLSearchParams#toString)
pub fn form_enc(t: &str) -> String {
    let mut o = String::new();
    for b in t.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => o.push(b as char),
            b' ' => o.push('+'),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}
/// `new URLSearchParams(pairs).toString()`
pub fn search_params(pairs: &[(String, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", form_enc(k), form_enc(v))).collect::<Vec<_>>().join("&")
}
/// `const u=new URL(url); for(const [k,v] of Object.entries(query)) u.searchParams.set(k,String(v)); u.toString()`
/// (`url` has no query of its own here; `set` of a repeated key keeps the first position)
pub fn with_query(url: &str, query: Option<&Value>) -> String {
    let mut pairs: Vec<(String, String)> = vec![];
    if let Some(Value::Object(q)) = query {
        for (k, v) in q {
            let v = js::to_js_string(v);
            match pairs.iter_mut().find(|(x, _)| x == k) {
                Some(p) => p.1 = v,
                None => pairs.push((k.clone(), v)),
            }
        }
    }
    if pairs.is_empty() {
        url.to_string()
    } else {
        format!("{url}?{}", search_params(&pairs))
    }
}
/// `encodeURIComponent`
pub fn uri_component(t: &str) -> String {
    let mut o = String::new();
    for b in t.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => o.push(b as char),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

// ---------------------------------------------------------------- HTTP
/// A fetch Response as the engines use it.
#[derive(Clone, Debug, Default)]
pub struct Resp {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}
impl Resp {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    /// `res.headers.get(name)` (null = None)
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers.get(&name.to_ascii_lowercase()).cloned()
    }
    /// `await res.json()` (Err = the SyntaxError, callers replace the text)
    pub fn json(&self) -> Result<Value, String> {
        let b = self.body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&self.body);
        serde_json::from_slice(b).map_err(|e| e.to_string())
    }
}

fn test_proxy() -> Option<String> {
    std::env::var("PENNY_BROKER_TEST_PROXY").ok().filter(|v| !v.is_empty())
}

/// `fetcher(url, {method, headers, body, signal: AbortSignal.timeout(timeout_ms)})`. Err = the rejection message.
pub async fn fetch(method: &str, url: &str, headers: Vec<(String, String)>, body: Option<Vec<u8>>, timeout_ms: u64) -> Result<Resp, String> {
    let (target, extra) = match test_proxy() {
        Some(p) => (format!("{p}/__fwd"), Some(url.to_string())),
        None => {
            if HARNESS.load(Ordering::SeqCst) {
                // never a real broker from the contract harness
                return Err("fetch failed".into());
            }
            (url.to_string(), None)
        }
    };
    let mut r = penny_core::http::Request::get(target);
    r.method = method.to_string();
    for (k, v) in headers {
        r = r.header(k, v);
    }
    if let Some(u) = extra {
        r = r.header("x-penny-url", u);
    }
    if let Some(b) = body {
        r.body = Some(b);
    }
    r = r.timeout(timeout_ms);
    // PENNY_HTTP_REPLAY must not answer broker requests from another batch's fixtures
    match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms + 50), penny_core::http::send(r)).await {
        Err(_) => Err("The operation was aborted due to timeout".into()),
        Ok(Err(e)) => {
            let t = format!("{e:#}");
            if t.contains("timed out") || t.contains("operation timed out") {
                Err("The operation was aborted due to timeout".into())
            } else {
                Err("fetch failed".into())
            }
        }
        Ok(Ok(res)) => Ok(Resp { status: res.status, headers: res.headers.clone().into_iter().collect(), body: res.body.clone() }),
    }
}

// ---------------------------------------------------------------- WebSocket
use tokio::io::{AsyncRead, AsyncWrite};
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub type Ws = tokio_tungstenite::WebSocketStream<Box<dyn Io>>;

fn tls() -> Arc<rustls::ClientConfig> {
    static C: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

/// `new WebSocket(url)` up to the open event. Err = connection / handshake failure (`error` + `close` in ws).
pub async fn ws_connect(url: &str) -> Result<Ws, String> {
    let url = match test_proxy() {
        Some(p) => format!("{}/__ws?u={}", p.replacen("http", "ws", 1), uri_component(url)),
        None => {
            if HARNESS.load(Ordering::SeqCst) {
                return Err("no network in the harness".into());
            }
            url.to_string()
        }
    };
    let u = url::Url::parse(&url).map_err(|e| e.to_string())?;
    let host = u.host_str().ok_or("no host")?.to_string();
    let secure = u.scheme() == "wss";
    let port = u.port().unwrap_or(if secure { 443 } else { 80 });
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await.map_err(|e| e.to_string())?;
    let _ = tcp.set_nodelay(true);
    let io: Box<dyn Io> = if secure {
        let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(|e| e.to_string())?;
        Box::new(tokio_rustls::TlsConnector::from(tls()).connect(name, tcp).await.map_err(|e| e.to_string())?)
    } else {
        Box::new(tcp)
    };
    let (ws, _) = tokio_tungstenite::client_async(url.as_str(), io).await.map_err(|e| e.to_string())?;
    Ok(ws)
}

// ---------------------------------------------------------------- safeStorage
pub mod ss {
    use base64::Engine as _;
    fn test() -> Option<String> {
        std::env::var("PENNY_BROKER_TEST_SAFESTORAGE").ok().filter(|v| !v.is_empty())
    }
    pub fn available() -> bool {
        match test().as_deref() {
            Some("off") => false,
            Some(_) => true,
            None => super::super::market_common::secure::available(),
        }
    }
    /// `encrypt(value)` of broker-backend: unavailable -> Error(L(ui.dee1e75172d7))
    pub fn encrypt(v: &str) -> Result<String, String> {
        if !available() {
            return Err(super::super::main_locale::l("ui.dee1e75172d7"));
        }
        match test().as_deref() {
            Some(_) => Ok(base64::engine::general_purpose::STANDARD.encode(format!("FAKE{v}"))),
            None => super::super::market_common::secure::encrypt(v),
        }
    }
    /// Node `Buffer.from(s,'base64')`: invalid characters skipped, '-'/'_' accepted, stops at '='
    pub fn lenient_b64(t: &str) -> Vec<u8> {
        let mut clean = String::new();
        for c in t.chars() {
            match c {
                'A'..='Z' | 'a'..='z' | '0'..='9' | '+' | '/' => clean.push(c),
                '-' => clean.push('+'),
                '_' => clean.push('/'),
                '=' => break,
                _ => {}
            }
        }
        while clean.len() % 4 == 1 {
            clean.pop();
        }
        base64::engine::general_purpose::STANDARD_NO_PAD.decode(clean.as_bytes()).unwrap_or_default()
    }
    /// `decrypt(value)` of broker-backend: '' for a falsy value or any failure
    pub fn decrypt(v: Option<&serde_json::Value>) -> String {
        let Some(serde_json::Value::String(t)) = v else { return String::new() };
        if t.is_empty() {
            return String::new();
        }
        match test().as_deref() {
            Some(_) => String::from_utf8_lossy(&lenient_b64(t)).strip_prefix("FAKE").map(str::to_string).unwrap_or_default(),
            None => super::super::market_common::secure::decrypt(t),
        }
    }
}

// ---------------------------------------------------------------- files
/// `fs.appendFileSync(file, line, 'utf8')`, errors ignored (audit log)
pub fn append(file: &std::path::Path, line: &str) {
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
        let _ = f.write_all(line.as_bytes());
    }
}
