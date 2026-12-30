//! Port of `lan-sync.cjs` (Penny 2.4.0 LAN sync): QR-pinned TLS server on port 39230 for up to two Android phones,
//! one-use pairing (QR token or six digits via pair-code), HMAC-signed requests, portable app-data snapshots,
//! phone -> PC API keys (approved on the PC), the read-only market proxy, devices / history, and the IPC channels
//! `lan-sync:{unlink,kill,joinOwner,keysQr,chartCache,status,pair,stop,revoke,history,name,renameDevice,mobile}`.
//!
//! Same wire format as the JS (the Android app talks to it): same paths, status codes, JSON bodies
//! (`JSON.stringify` bytes), same HMAC, same certificate DER/PEM layout (`sync_common::generate_cert`), same
//! response head bytes as Node 24 (`sync_common::response_bytes`). Same files: `lan-sync.json`, `lan-history.json`,
//! `lan-history.log` (+`.1` above 1 MiB), `mobile-state.json` (via `mobile-state-<uuid>.tmp`), snapshot copies under
//! `%TEMP%\penny-lan-sync-<uuid>\<uuid>\<sha256(path)>`.
//!
//! Host pieces are hooks (`Hooks`), filled by `register` with the Rust equivalents of what the JS register() passes:
//! the page's localStorage / watchlist / key-save code runs through `sync_common::execute_js` in the main window,
//! the key-approval dialog is `confirm_secrets_dialog`, the lock is `security::locked()`.
//! relay-client is called directly (`relay_client::{watch_outbox_now, apply_watch_authority, forget, send_wipe,
//! relay_info, auto_join, pc_name_changed}`, see `app_relay_props`); its calls back into lan-sync go through
//! `relay_hook_op` (to be chained into `relay_client::set_hook` by the integrator). toss-backend's `tossRequest` is
//! settable (`set_toss_request`, STAGE10-TODO).
//!
//! Known differences:
//! - V8 TypeError texts are reproduced only for `null` request bodies (`Cannot read properties of null (reading 'x')`);
//!   JSON.parse errors use `market_common::json_parse_error` (common shapes only); OS error texts are Rust's.
//! - A second `start()` while the first failed retries instead of sharing the first rejection.
//! - Request bodies of answers sent before the body is read (403/423/429) are drained; Node discards them too.
//! - `lan-sync.json` that is valid JSON but not an object, or a non-array `devices`, is treated as empty (the JS
//!   constructor would throw and the whole app start would fail).
//! - Secret provider labels are looked up on use, the JS fixed them at module load (only differs after a language switch).
//! - The QR PNG bytes come from the `png` crate (same pixels as node-qrcode, other deflate), the key-QR deflate is
//!   zlib-rs level 9 (inflates to the same JSON; the compressed bytes may differ from Node's zlib).
use super::main_locale::{l, t};
use super::owner_link::{self, OwnerSync};
use super::pair_code::PairCode;
use super::sec_common::{b64, js_number, node_b64_decode, num, random_bytes, stringify};
use super::shared_chart_cache::SharedChartCache;
use super::sync_common::{self as sc, b64url, random_uuid, res, sha256_hex, BoxFut, HttpReq, HttpRes, Secure};
use crate::ipc::{undef, Ctx, Router};
use crate::jsutil::{js_string, len16, slice16};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const MAX_PHONES: usize = 2;
pub const EXPIRE_MS: f64 = 14.0 * 86400000.0;
const HISTORY_MAX: usize = 300;
const COALESCE_MS: f64 = 10.0 * 60000.0;
const PROTOCOL: u32 = 1;
pub const PORT: u16 = 39230;
const TTL: f64 = 120000.0;
const CHUNK: u64 = 512 * 1024;
const ROOTS: [&str; 8] = ["chart-history-v1", "crypto-history", "broker-history", "extensions", "modules", "sec-data-v1", "fmp-data-v1", "financial-data-v1"];
const HEAVY: [&str; 3] = ["chart-history-v1", "crypto-history", "broker-history"];
const LIGHT_FILES: u64 = 2000;
const LIGHT_BYTES: u64 = 200 * 1024 * 1024;
const EXCLUDE: [&str; 6] = ["lan-sync.json", "security.json", "vault.json", "vault-meta.json", "mobile-state.json", "relay.json"];

type R<T> = Result<T, String>;
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

// ====================================================================== small JS helpers

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}
fn null_read(k: &str) -> String {
    format!("Cannot read properties of null (reading '{k}')")
}
fn undef_read(k: &str) -> String {
    format!("Cannot read properties of undefined (reading '{k}')")
}
/// `p.k` on a parsed body: TypeError for null, undefined for other primitives.
fn prop<'a>(p: &'a Value, k: &str) -> R<Option<&'a Value>> {
    match p {
        Value::Null => Err(null_read(k)),
        Value::Object(m) => Ok(m.get(k)),
        _ => Ok(None),
    }
}
fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.as_object().and_then(|m| m.get(k))
}
fn str_of(v: Option<&Value>) -> String {
    v.map(js_string).unwrap_or_else(|| "undefined".into())
}
fn strict(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        (Some(x @ (Value::Null | Value::Bool(_) | Value::String(_))), Some(y)) => x == y,
        _ => false,
    }
}
fn n_or0(v: Option<&Value>) -> f64 {
    if truthy(v) {
        js_number(v.unwrap())
    } else {
        0.0
    }
}
fn json_parse(body: &str) -> R<Value> {
    serde_json::from_str(body).map_err(|_| property_name_error(body).unwrap_or_else(|| super::market_common::json_parse_error(body)))
}
/// V8 (Node 24 / Electron): a top-level `{` not followed by `"` or `}` gives
/// `Expected property name or '}' in JSON at position N (line L column C)` (market_common covers the other shapes).
fn property_name_error(body: &str) -> Option<String> {
    let ws = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r');
    let lead = body.len() - body.trim_start_matches(ws).len();
    if !body[lead..].starts_with('{') {
        return None;
    }
    let after = lead + 1;
    let rest = &body[after..];
    let k = after + (rest.len() - rest.trim_start_matches(ws).len());
    if matches!(body[k..].chars().next(), Some('"') | Some('}')) {
        return None;
    }
    let pos = body[..k].encode_utf16().count();
    let line = body[..k].matches('\n').count() + 1;
    let col = body[..k].rsplit('\n').next().unwrap_or("").encode_utf16().count() + 1;
    Some(format!("Expected property name or '}}' in JSON at position {pos} (line {line} column {col})"))
}
fn re(p: &str) -> regex::Regex {
    regex::Regex::new(p).unwrap()
}
/// `regex.test(x)` (coerces like JS: undefined -> "undefined")
fn test(p: &str, v: Option<&Value>) -> bool {
    re(p).is_match(&str_of(v))
}

/// `cleanName(v)`
pub fn clean_name(v: Option<&Value>) -> String {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => js_string(x),
    };
    let s: String = s.chars().filter(|c| !matches!(*c as u32, 0..=0x1f | 0x7f)).collect();
    slice16(penny_core::app_preferences::jsjson::trim(&s), 30)
}

/// `allowed(name)`
pub fn allowed(name: &str) -> bool {
    let first = name.split('/').next().unwrap_or("");
    len16(name) < 240
        && !name.contains('\\')
        && !name.split('/').any(|p| p.is_empty() || p == "." || p == "..")
        && !name.chars().any(|c| c == ':' || (c as u32) < 0x20)
        && (ROOTS.contains(&first) || (!name.contains('/') && name.ends_with(".json") && !EXCLUDE.contains(&name)))
}

/// `signature(secret, method, url, time, nonce, body)`
pub fn signature(secret: &str, method: &str, url: &str, time: &str, nonce: &str, body: &str) -> String {
    use hmac::Mac as _;
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&node_b64_decode(secret)).unwrap();
    mac.update([method, url, time, nonce, &sha256_hex(body.as_bytes())].join("\n").as_bytes());
    super::sec_common::hex(&mac.finalize().into_bytes())
}

fn constant(a: Option<&Value>, b: &str) -> bool {
    use subtle::ConstantTimeEq as _;
    let x = str_of(a);
    x.len() == b.len() && bool::from(x.as_bytes().ct_eq(b.as_bytes()))
}

// ====================================================================== portable configs / key QR

fn open_secret(secure: &dyn Secure, v: &str) -> R<String> {
    secure.decrypt(&node_b64_decode(v))
}

/// `portable(value, secure)`: stored `enc:` strings and `*Encrypted` fields decrypted (throws like the JS).
pub fn portable(value: &Value, secure: &dyn Secure) -> R<Value> {
    Ok(match value {
        Value::String(s) if s.starts_with("enc:") => json!(open_secret(secure, &s[4..])?),
        Value::Array(a) => Value::Array(a.iter().map(|v| portable(v, secure)).collect::<R<_>>()?),
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, v) in m {
                match v {
                    Value::String(s) if k.ends_with("Encrypted") && !s.is_empty() => {
                        let enc = s.strip_prefix("enc:").unwrap_or(s);
                        out.insert(k[..k.len() - 9].to_string(), json!(open_secret(secure, enc)?));
                    }
                    _ => {
                        out.insert(k.clone(), portable(v, secure)?);
                    }
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    })
}

pub fn portable_file(name: &str, value: &Value, secure: &dyn Secure) -> R<Value> {
    let mut out = portable(value, secure)?;
    let open = |v: &str| open_secret(secure, v).unwrap_or_default();
    if let Value::Object(m) = &mut out {
        if name == "alpaca.json" {
            if let Some(Value::String(s)) = m.get("secret") {
                let x = open(s);
                m.insert("secret".into(), json!(x));
            }
        }
        if name == "grok-settings.json" || name == "grok-connection.json" {
            if let Some(Value::String(s)) = m.get("encrypted") {
                let x = open(s);
                m.insert("key".into(), json!(x));
                m.shift_remove("encrypted");
            }
        }
        if name == "discord-settings.json" {
            if let Some(Value::String(s)) = m.get("encrypted") {
                let x = open(s);
                m.insert("webhook".into(), json!(x));
                m.shift_remove("encrypted");
            }
        }
    }
    Ok(out)
}

pub const KEY_QR_GROUPS: [(&str, &str, &[&str]); 10] = [
    ("toss", "settings.json", &["clientId", "clientSecret"]),
    ("broker:kis", "broker-settings.json", &["appKey", "appSecret", "accountNumber"]),
    ("broker:kiwoom", "broker-settings.json", &["appKey", "appSecret"]),
    ("broker:ls", "broker-settings.json", &["appKey", "appSecret"]),
    ("fmp", "fmp-settings.json", &["apiKey"]),
    ("sec", "sec-settings.json", &["contact"]),
    ("alpaca", "alpaca.json", &["keyId", "secret"]),
    ("grok", "grok-settings.json|grok-connection.json", &["key"]),
    ("discord", "discord-settings.json", &["webhook"]),
    ("coinalyze", "coinflow-settings.json", &["apiKey"]),
];

/// `keyQrPayload(configs, {pc, now})` -> {count, groups, text, json}. `json` is the payload before deflate (test aid).
pub fn key_qr_payload(configs: &Map<String, Value>, pc: &str, now: f64) -> Value {
    let mut k = Map::new();
    for (id, files, fields) in KEY_QR_GROUPS {
        for f in files.split('|') {
            let Some(mut src) = configs.get(f).filter(|v| v.is_object() || v.is_array()) else { continue };
            if let Some(b) = id.strip_prefix("broker:") {
                match get(src, "profiles").filter(|p| truthy(Some(p))).and_then(|p| get(p, b)) {
                    Some(x) if x.is_object() || x.is_array() => src = x,
                    _ => continue,
                }
            }
            let mut one = Map::new();
            for n in fields.iter() {
                if let Some(Value::String(s)) = get(src, n) {
                    let tr = penny_core::app_preferences::jsjson::trim(s);
                    if !tr.is_empty() {
                        one.insert(n.to_string(), json!(tr));
                    }
                }
            }
            if !one.is_empty() {
                k.insert(id.to_string(), Value::Object(one));
                break;
            }
        }
    }
    let payload = stringify(&json!({"v": 1, "t": num(now), "pc": slice16(pc, 40), "k": Value::Object(k.clone())}));
    use std::io::Write as _;
    let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(9));
    let _ = z.write_all(payload.as_bytes());
    let raw = z.finish().unwrap_or_default();
    json!({"count": k.len(), "groups": k.keys().cloned().collect::<Vec<_>>(), "text": format!("PENNYKEYS1.{}", b64url(&raw)), "json": payload})
}

// ====================================================================== validation

fn secret_label(p: &str) -> Option<(String, &'static [&'static str])> {
    Some(match p {
        "toss" => (l("ui.24dca714433f"), &["clientId", "clientSecret"][..]),
        "broker" => (l("ui.77e133f69663"), &["provider", "appKey", "appSecret", "accountNumber"][..]),
        "alpaca" => ("Alpaca API".into(), &["keyId", "secret"][..]),
        "grok" => (l("ui.143be600942f"), &["key"][..]),
        "fmp" => (l("ui.4b571be709ef"), &["apiKey"][..]),
        "sec" => (l("ui.e232c1da2188"), &["contact"][..]),
        "discord" => (l("ui.c72a4b423b4c"), &["webhook"][..]),
        "coinalyze" => ("Coinalyze API".into(), &["apiKey"][..]),
        _ => return None,
    })
}

/// `validateSecrets(input)` -> [{provider, label, fields}]
pub fn validate_secrets(input: &Value) -> R<Vec<Value>> {
    let items = get(input, "items").and_then(Value::as_array);
    if !truthy(Some(input)) || !input.is_object() && !input.is_array() || items.is_none_or(|a| a.is_empty() || a.len() > 12) {
        return Err("Invalid secrets request".into());
    }
    let mut out = Vec::new();
    for item in items.unwrap() {
        let provider = get(item, "provider").filter(|p| !p.is_null()).map(js_string);
        let spec = if truthy(Some(item)) { provider.as_deref().and_then(secret_label) } else { None };
        let fields = get(item, "fields");
        let Some((label, allowed)) = spec.filter(|_| truthy(fields) && fields.is_some_and(Value::is_object)) else {
            return Err("Unsupported secret provider".into());
        };
        let f = fields.unwrap().as_object().unwrap();
        if f.is_empty() || f.keys().any(|k| !allowed.contains(&k.as_str())) {
            return Err("Unsupported secret field".into());
        }
        let bad = re(r"[\x00-\x08\x0b-\x1f]");
        for v in f.values() {
            match v {
                Value::String(s) if len16(s) <= 1000 && !bad.is_match(s) => {}
                _ => return Err("Invalid secret value".into()),
            }
        }
        let provider = provider.unwrap();
        if provider == "broker" {
            let bp = f.get("provider").filter(|v| truthy(Some(v))).map(js_string).unwrap_or_default();
            if !re("^[a-z]{2,12}$").is_match(&bp) {
                return Err("Invalid broker".into());
            }
            if !f.keys().any(|k| k != "provider") {
                return Err("Empty broker secret".into());
            }
        }
        let label = if provider == "broker" { format!("{label} · {}", str_of(f.get("provider"))) } else { label };
        out.push(json!({"provider": get(item, "provider").cloned().unwrap_or(Value::Null), "label": label, "fields": Value::Object(f.clone())}));
    }
    Ok(out)
}

fn is_num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
}

/// `validateMobile(v)`
pub fn validate_mobile(v: &Value) -> R<Value> {
    let watch = get(v, "watch").and_then(Value::as_array);
    if !truthy(Some(v)) || !(v.is_object() || v.is_array()) || watch.is_none_or(|w| w.len() > 500) {
        return Err("Invalid mobile state".into());
    }
    for w in watch.unwrap() {
        let s = |k| prop(w, k);
        let sym = s("symbol")?;
        let ok = matches!(sym, Some(Value::String(x)) if len16(x) <= 80)
            && matches!(s("name")?, Some(Value::String(x)) if len16(x) <= 100)
            && s("provider")?.and_then(Value::as_str).is_some_and(|p| ["upbit", "binance", "csv", "demo", "pc"].contains(&p))
            && matches!(s("tags")?, Some(Value::Array(t)) if t.len() <= 20 && t.iter().all(|x| matches!(x, Value::String(s) if len16(s) <= 40)));
        if !ok {
            return Err("Invalid watch item".into());
        }
    }
    let weights = get(v, "weights").and_then(Value::as_array);
    let wok = weights.is_some_and(|w| {
        w.len() == 4 && w.iter().all(|n| is_num(Some(n)).is_some_and(|f| f.fract() == 0.0 && (0.0..=100.0).contains(&f))) && w.iter().map(|n| n.as_f64().unwrap()).sum::<f64>() == 100.0
    });
    if !wok {
        return Err("Invalid weights".into());
    }
    let alerts = get(v, "alerts").and_then(Value::as_array);
    match alerts {
        Some(a) if a.len() <= 500 => {
            for x in a {
                let price = prop(x, "price")?;
                let bad = !is_num(price).is_some_and(|f| f.is_finite() && f > 0.0)
                    || !prop(x, "direction")?.and_then(Value::as_str).is_some_and(|d| d == "above" || d == "below")
                    || !prop(x, "provider")?.and_then(Value::as_str).is_some_and(|p| ["upbit", "binance", "pc"].contains(&p))
                    || !prop(x, "symbol")?.is_some_and(Value::is_string);
                if bad {
                    return Err("Invalid alerts".into());
                }
            }
        }
        _ => return Err("Invalid alerts".into()),
    }
    let mut settings = None;
    if let Some(sv) = get(v, "settings") {
        let poll = get(sv, "poll").map(js_number).unwrap_or(f64::NAN);
        let ok = truthy(Some(sv))
            && (sv.is_object() || sv.is_array())
            && get(sv, "theme").and_then(Value::as_str).is_some_and(|x| ["dark", "light", "system"].contains(&x))
            && [5.0, 15.0, 30.0].contains(&poll)
            && get(sv, "color").and_then(Value::as_str).is_some_and(|x| x == "global" || x == "korea");
        if !ok {
            return Err("Invalid settings".into());
        }
        settings = Some(json!({"theme": sv["theme"], "poll": num(poll), "color": sv["color"]}));
    }
    if let Some(w) = get(v, "watchSync") {
        let ok = truthy(Some(w))
            && (w.is_object() || w.is_array())
            && get(w, "v").and_then(Value::as_f64) == Some(2.0)
            && get(w, "items").and_then(Value::as_array).is_some_and(|a| a.len() <= 1000)
            && matches!(get(w, "phone"), Some(Value::String(p)) if len16(p) <= 80);
        if !ok {
            return Err("Invalid watch sync".into());
        }
    }
    let mut out = Map::new();
    for k in ["watch", "watchSync", "weights", "alerts", "history", "portfolios", "indicatorSettings", "settings", "drawings", "templates"] {
        if k == "settings" {
            if let Some(s) = &settings {
                out.insert(k.into(), s.clone());
            }
            continue;
        }
        if let Some(x) = get(v, k) {
            out.insert(k.into(), x.clone());
        }
    }
    // JSON.parse(JSON.stringify(...)): numbers normalized like JS
    Ok(serde_json::from_str(&stringify(&Value::Object(out))).unwrap_or(Value::Null))
}

/// Toss read-only market paths the phone may proxy.
pub fn toss_proxy_path(p: &str) -> bool {
    re(r"^/api/v1/(candles|market-indicators/(KOSPI|KOSDAQ)/candles|prices)\?[A-Za-z0-9._%=&,:+-]{1,800}$").is_match(p)
}

// desk-services.cjs validateOrder: the Rust port in desk_services.rs (batch 10.6). broker-orders.cjs
// validateBrokerOrder: broker_orders.rs (batch 10.6).
fn validate_toss_order(input: &Value) -> R<Value> {
    super::desk_services::validate_order(input)
}

fn validate_broker_order(input: &Value) -> R<Value> {
    super::broker_orders::validate_broker_order(input)
}

// ====================================================================== hooks

pub type AsyncFn0<T> = Arc<dyn Fn() -> BoxFut<R<T>> + Send + Sync>;
pub type AsyncFn1<A, T> = Arc<dyn Fn(A) -> BoxFut<R<T>> + Send + Sync>;
pub type AsyncFn2<A, B, T> = Arc<dyn Fn(A, B) -> BoxFut<R<T>> + Send + Sync>;

/// The constructor options of the JS class that are functions.
#[derive(Clone)]
pub struct Hooks {
    pub browser: AsyncFn0<Value>,
    pub market: AsyncFn2<String, Value, Value>,
    pub on_mobile: AsyncFn1<Value, ()>,
    /// `watchOutbox()`: Value::Null = null
    pub watch_outbox: AsyncFn0<Value>,
    pub access: Arc<dyn Fn() -> bool + Send + Sync>,
    pub on_change: Arc<dyn Fn() + Send + Sync>,
    pub approve_secrets: AsyncFn1<Value, bool>,
    pub secrets: AsyncFn2<String, Value, ()>,
    pub network_addresses: Option<AsyncFn0<Vec<String>>>,
}

impl Default for Hooks {
    fn default() -> Self {
        Hooks {
            browser: Arc::new(|| Box::pin(async { Ok(json!({})) })),
            market: Arc::new(|_, _| Box::pin(async { Err("PC market unavailable".to_string()) })),
            on_mobile: Arc::new(|_| Box::pin(async { Ok(()) })),
            watch_outbox: Arc::new(|| Box::pin(async { Ok(Value::Null) })),
            access: Arc::new(|| true),
            on_change: Arc::new(|| {}),
            approve_secrets: Arc::new(|_| Box::pin(async { Ok(false) })),
            secrets: Arc::new(|_, _| Box::pin(async { Err("PC secrets unavailable".to_string()) })),
            network_addresses: None,
        }
    }
}

/// Properties relay-client sets on the LanSync object (`sync.onRelay = ...`).
#[derive(Clone, Default)]
pub struct RelayProps {
    pub on_relay_info: Option<AsyncFn0<Value>>,
    pub on_relay: Option<AsyncFn1<Value, Value>>,
    pub on_pc_name: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

pub struct Opts {
    pub root: PathBuf,
    pub secure: Arc<dyn Secure>,
    pub hooks: Hooks,
    /// None = `os.hostname()`
    pub name: Option<String>,
    pub now: Clock,
    pub host: String,
    pub port: u16,
    pub expire_ms: f64,
    pub max_phones: usize,
}

// ====================================================================== state

struct Pair {
    token: String,
    expires: f64,
    authority: &'static str,
    expected_install_id: Value,
}

struct Intent {
    device: String,
    expires: f64,
    order: Value,
    account: Value,
}

struct Snap {
    directory: PathBuf,
    device: String,
    /// path -> (frozen, size, sha256)
    files: HashMap<String, (PathBuf, u64, String)>,
    expires: f64,
}

struct State {
    saved: Map<String, Value>,
    history: Vec<Value>,
    name: String,
    host: String,
    port: u16,
    pair: Option<Pair>,
    owner_pairing: Option<Value>,
    code_pair: PairCode,
    chart_cache: SharedChartCache,
    skipped: Vec<String>,
    pair_attempts: HashMap<String, (u32, f64)>,
    intents: Vec<(String, Intent)>,
    nonces: Vec<(String, f64)>,
    requests: HashMap<String, (f64, u64)>,
    snapshots: Vec<(String, Snap)>,
    fingerprint: Option<String>,
    running: bool,
    expire_ms: f64,
}

pub struct LanSync {
    st: Mutex<State>,
    root: PathBuf,
    file: PathBuf,
    hfile: PathBuf,
    snapshot_root: PathBuf,
    secure: Arc<dyn Secure>,
    hooks: Hooks,
    relay: Mutex<RelayProps>,
    now: Clock,
    max_phones: usize,
    server: tokio::sync::Mutex<Option<sc::Server>>,
    start_lock: tokio::sync::Mutex<()>,
    timers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    busy: AtomicBool,
    secret_busy: AtomicBool,
    owner_joining: AtomicBool,
}

fn devices(saved: &Map<String, Value>) -> &Vec<Value> {
    static EMPTY: Vec<Value> = Vec::new();
    saved.get("devices").and_then(Value::as_array).unwrap_or(&EMPTY)
}
fn devices_mut(saved: &mut Map<String, Value>) -> &mut Vec<Value> {
    if !saved.get("devices").is_some_and(Value::is_array) {
        saved.insert("devices".into(), json!([]));
    }
    saved.get_mut("devices").unwrap().as_array_mut().unwrap()
}
fn dev_id(d: &Value) -> String {
    get(d, "id").and_then(Value::as_str).unwrap_or("").to_string()
}

fn normalize(saved: &mut Map<String, Value>) {
    if !truthy(saved.get("devices")) || !saved.get("devices").is_some_and(Value::is_array) {
        saved.insert("devices".into(), json!([]));
    }
    let d = devices_mut(saved);
    d.sort_by(|a, b| {
        let x = n_or0(get(a, "pairedAt")) - n_or0(get(b, "pairedAt"));
        x.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
    });
    if !d.iter().any(|x| truthy(get(x, "main"))) && !d.is_empty() {
        d[0]["main"] = json!(true);
    }
    let mut seen = false;
    for x in d.iter_mut() {
        if truthy(get(x, "main")) && seen {
            x["main"] = json!(false);
        }
        if truthy(get(x, "main")) {
            seen = true;
        }
    }
    let main = d.iter().position(|x| truthy(get(x, "main")));
    for (i, x) in d.iter_mut().enumerate() {
        if let Value::Object(m) = x {
            m.insert("kind".into(), json!("android"));
            m.insert("slot".into(), json!(if Some(i) == main { 1 } else { 2 }));
        }
    }
}

fn label(d: &Value) -> String {
    format!("{}{}{}", l("ui.b32de8bc0e3b"), str_of(get(d, "slot")), if truthy(get(d, "main")) { l("ui.4d4ac110ccd3") } else { String::new() })
}

fn put_opt(m: &mut Map<String, Value>, k: &str, v: Option<&Value>) {
    if let Some(v) = v {
        m.insert(k.into(), v.clone());
    }
}

fn info(d: &Value, me: Option<&str>) -> Value {
    let mut m = Map::new();
    put_opt(&mut m, "id", get(d, "id"));
    put_opt(&mut m, "name", get(d, "name"));
    m.insert("custom".into(), json!(truthy(get(d, "custom"))));
    m.insert("kind".into(), json!("android"));
    put_opt(&mut m, "slot", get(d, "slot"));
    m.insert("main".into(), json!(truthy(get(d, "main"))));
    m.insert("label".into(), json!(label(d)));
    put_opt(&mut m, "pairedAt", get(d, "pairedAt"));
    m.insert("lastSync".into(), if truthy(get(d, "lastSync")) { d["lastSync"].clone() } else { Value::Null });
    m.insert("lastSeen".into(), if truthy(get(d, "lastSeen")) { d["lastSeen"].clone() } else { Value::Null });
    m.insert("me".into(), json!(me.is_some_and(|me| get(d, "id").and_then(Value::as_str) == Some(me))));
    Value::Object(m)
}

fn read_json(p: &Path) -> Option<Value> {
    penny_core::user_json::parse(&String::from_utf8_lossy(&std::fs::read(p).ok()?)).ok()
}

fn write_atomic(file: &Path, data: &str) -> R<()> {
    penny_core::user_json::before_replace(file).map_err(|e| e.to_string())?;
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", file.display()));
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, file).map_err(|e| e.to_string())
}

impl LanSync {
    /// `new LanSync({...})`
    pub fn new(o: Opts) -> Arc<Self> {
        let now = o.now.clone();
        let snapshot_root = sc::tmpdir().join(format!("penny-lan-sync-{}", random_uuid()));
        let root = std::path::absolute(&o.root).unwrap_or(o.root.clone());
        let file = root.join("lan-sync.json");
        let mut saved = match penny_core::user_json::read_object(&file) {
            Some(m) => m,
            _ => {
                let mut m = Map::new();
                m.insert("devices".into(), json!([]));
                m
            }
        };
        let mut name = o.name.clone().unwrap_or_else(sc::hostname);
        if truthy(saved.get("pcName")) {
            name = js_string(&saved["pcName"]);
        }
        let hfile = root.join("lan-history.json");
        let history = match penny_core::user_json::read(&hfile) {
            Some(Value::Array(a)) => a,
            _ => Vec::new(),
        };
        normalize(&mut saved);
        saved.shift_remove("connectionOwner");
        let (n1, n2) = (now.clone(), now.clone());
        Arc::new(LanSync {
            st: Mutex::new(State {
                saved,
                history,
                name,
                host: o.host,
                port: o.port,
                pair: None,
                owner_pairing: None,
                code_pair: PairCode::new(Box::new(move || n1())),
                chart_cache: SharedChartCache::new(Some(Box::new(move || n2()))),
                skipped: Vec::new(),
                pair_attempts: HashMap::new(),
                intents: Vec::new(),
                nonces: Vec::new(),
                requests: HashMap::new(),
                snapshots: Vec::new(),
                fingerprint: None,
                running: false,
                expire_ms: o.expire_ms,
            }),
            root,
            file,
            hfile,
            snapshot_root,
            secure: o.secure,
            hooks: o.hooks,
            relay: Mutex::new(RelayProps::default()),
            now,
            max_phones: o.max_phones,
            server: tokio::sync::Mutex::new(None),
            start_lock: tokio::sync::Mutex::new(()),
            timers: Mutex::new(Vec::new()),
            busy: AtomicBool::new(false),
            secret_busy: AtomicBool::new(false),
            owner_joining: AtomicBool::new(false),
        })
    }

    pub fn set_relay_props(&self, p: RelayProps) {
        *self.relay.lock().unwrap() = p;
    }

    fn encryption(&self) -> R<()> {
        if self.secure.available() {
            Ok(())
        } else {
            Err(l("ui.b61477e3a508"))
        }
    }
    fn seal(&self, v: &str) -> R<String> {
        self.encryption()?;
        Ok(b64(&self.secure.encrypt(v)?))
    }
    fn unseal(&self, v: &Value) -> R<String> {
        self.secure.decrypt(&node_b64_decode(&str_of(Some(v))))
    }

    fn persist_locked(&self, st: &State) -> R<()> {
        write_atomic(&self.file, &stringify(&Value::Object(st.saved.clone())))
    }
    pub fn persist(&self) -> R<()> {
        let st = self.st.lock().unwrap();
        self.persist_locked(&st)
    }

    /// `note(kind, device, detail)`: history entry (sync/push coalesced for 10 minutes), log line, history file.
    fn note(&self, st: &mut State, kind: &str, device: Option<&Value>, detail: Value) {
        let now = (self.now)();
        let dev = device.map(|d| {
            let mut m = Map::new();
            let id = if truthy(get(d, "id")) { js_string(&d["id"]) } else { String::new() };
            m.insert("id".into(), json!(slice16(&id, 8)));
            put_opt(&mut m, "name", get(d, "name"));
            if truthy(get(d, "slot")) {
                m.insert("label".into(), json!(label(d)));
            }
            Value::Object(m)
        });
        let entry = json!({"t": num(now), "kind": kind, "device": dev.clone().unwrap_or(Value::Null), "detail": detail.clone(), "count": 1});
        let last = st.history.last_mut();
        let coalesce = (kind == "sync" || kind == "push")
            && last.as_ref().is_some_and(|last| {
                get(last, "kind").and_then(Value::as_str) == Some(kind)
                    && strict(get(last, "device").and_then(|d| get(d, "id")), dev.as_ref().and_then(|d| get(d, "id")))
                    && now - js_number(last.get("t").unwrap_or(&Value::Null)) < COALESCE_MS
            });
        if coalesce {
            let last = st.history.last_mut().unwrap();
            last["t"] = num(now);
            let c = if truthy(get(last, "count")) { js_number(&last["count"]) } else { 1.0 };
            last["count"] = num(c + 1.0);
        } else {
            st.history.push(entry);
        }
        if st.history.len() > HISTORY_MAX {
            let n = st.history.len() - HISTORY_MAX;
            st.history.drain(..n);
        }
        let devtxt = match &dev {
            Some(d) => format!(
                "{} {}",
                get(d, "label").filter(|v| truthy(Some(v))).map(js_string).unwrap_or_default(),
                get(d, "name").filter(|v| truthy(Some(v))).map(js_string).unwrap_or_default()
            ),
            None => String::new(),
        };
        let iso = sc::iso(now).replace('T', " ");
        let mut kind_pad = kind.to_string();
        while len16(&kind_pad) < 11 {
            kind_pad.push(' ');
        }
        let line = format!("{}  {kind_pad}{devtxt}  {}\n", slice16(&iso, 19), stringify(&detail));
        let log = self.root.join("lan-history.log");
        if std::fs::metadata(&log).is_ok_and(|m| m.len() > 1048576) {
            let _ = std::fs::rename(&log, self.root.join("lan-history.log.1"));
        }
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
            let _ = f.write_all(line.as_bytes());
        }
        let _ = write_atomic(&self.hfile, &stringify(&Value::Array(st.history.clone())));
    }

    // ------------------------------------------------------------ start / stop

    /// Boxed `start()`: breaks the start -> handle -> bootstrap -> start cycle for the `Send` check.
    pub fn start_boxed(self: &Arc<Self>) -> BoxFut<R<()>> {
        let me = self.clone();
        Box::pin(async move { me.start().await })
    }

    pub async fn start(self: &Arc<Self>) -> R<()> {
        let _g = self.start_lock.lock().await;
        if self.server.lock().await.is_some() {
            return Ok(());
        }
        self.encryption()?;
        if let Some(na) = &self.hooks.network_addresses {
            let a = na().await?;
            if a.is_empty() {
                return Err(l("ui.cb7c20ad1ab1"));
            }
            self.st.lock().unwrap().host = a[0].clone();
        }
        let (cert, key_sealed) = {
            let st = self.st.lock().unwrap();
            (st.saved.get("cert").cloned(), st.saved.get("privateKey").cloned())
        };
        let (cert, key) = if !truthy(cert.as_ref()) || !truthy(key_sealed.as_ref()) {
            let (c, k) = tokio::task::spawn_blocking({
                let now = super::sec_common::now_ms();
                move || sc::generate_cert(now)
            })
            .await
            .map_err(|e| e.to_string())??;
            let sealed = self.seal(&k)?;
            let mut st = self.st.lock().unwrap();
            st.saved.insert("cert".into(), json!(c));
            st.saved.insert("privateKey".into(), json!(sealed));
            self.persist_locked(&st)?;
            (c, k)
        } else {
            let c = js_string(cert.as_ref().unwrap());
            (c, self.unseal(key_sealed.as_ref().unwrap())?)
        };
        let fp = sc::cert_fingerprint(&cert)?;
        let cfg = sc::tls_server_config(&cert, &key)?;
        let (host, port) = {
            let mut st = self.st.lock().unwrap();
            st.fingerprint = Some(fp);
            (st.host.clone(), st.port)
        };
        let me = Arc::downgrade(self);
        let me2 = me.clone();
        let pre: sc::PreFn = Arc::new(move |remote: &str| me.upgrade().and_then(|s| s.precheck(remote)));
        let handle: sc::HandleFn = Arc::new(move |req: HttpReq| {
            let me = me2.clone();
            Box::pin(async move {
                match me.upgrade() {
                    Some(s) => s.handle(req).await,
                    None => res(404, &json!({"error": "Not found"})),
                }
            })
        });
        let server = match sc::serve(&host, port, cfg, pre, handle).await {
            Ok(s) => s,
            Err(e) => return Err(if e.kind() == std::io::ErrorKind::AddrInUse { l("ui.5c3c6d33c473") } else { e.to_string() }),
        };
        {
            let mut st = self.st.lock().unwrap();
            st.port = server.port;
            st.running = true;
            st.saved.insert("enabled".into(), json!(true));
            self.persist_locked(&st)?;
        }
        *self.server.lock().await = Some(server);
        // JS: `void this.expire()` runs its synchronous part before start() resolves
        self.expire().await;
        let weak = Arc::downgrade(self);
        let mut timers = vec![tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30 * 60)).await;
                let Some(s) = weak.upgrade() else { return };
                s.expire().await;
            }
        })];
        if let Some(na) = self.hooks.network_addresses.clone() {
            let weak = Arc::downgrade(self);
            timers.push(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                    let Some(s) = weak.upgrade() else { return };
                    let host = s.st.lock().unwrap().host.clone();
                    let gone = match na().await {
                        Ok(a) => !a.contains(&host),
                        Err(_) => true,
                    };
                    if gone {
                        // stop() aborts this timer: run it detached
                        tokio::spawn(async move {
                            let _ = s.stop(true).await;
                        });
                        return;
                    }
                }
            }));
        }
        self.timers.lock().unwrap().extend(timers);
        Ok(())
    }

    pub async fn stop(&self, persist: bool) -> R<()> {
        drop(self.start_lock.lock().await);
        for t in self.timers.lock().unwrap().drain(..) {
            t.abort();
        }
        let snaps = {
            let mut st = self.st.lock().unwrap();
            if persist {
                st.saved.insert("enabled".into(), json!(false));
                self.persist_locked(&st)?;
            }
            st.running = false;
            st.pair = None;
            st.code_pair.clear();
            st.intents.clear();
            std::mem::take(&mut st.snapshots)
        };
        let s = self.server.lock().await.take();
        if let Some(s) = s {
            s.close().await;
        }
        for (_, s) in snaps {
            self.clean_snapshot(&s.directory);
        }
        Ok(())
    }

    fn clean_snapshot(&self, dir: &Path) {
        let target = std::path::absolute(dir).unwrap_or(dir.to_path_buf());
        let root = std::path::absolute(&self.snapshot_root).unwrap_or(self.snapshot_root.clone());
        if !target.starts_with(&root) || target == root {
            return;
        }
        for _ in 0..4 {
            if std::fs::remove_dir_all(&target).is_ok() || !target.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    // ------------------------------------------------------------ devices

    pub async fn expire(&self) {
        let (now, list, ms) = {
            let st = self.st.lock().unwrap();
            ((self.now)(), devices(&st.saved).clone(), st.expire_ms)
        };
        for d in list {
            let last = ["lastSeen", "lastSync", "pairedAt"].iter().find_map(|k| get(&d, k).filter(|v| truthy(Some(v)))).map(js_number).unwrap_or(0.0);
            if last != 0.0 && now - last > ms {
                let by = format!("{}{}{}", l("ui.911934228769"), crate::jsutil::js_num((ms / 86400000.0).round()), l("ui.c58a7d2c0ad9"));
                let _ = self.revoke(&dev_id(&d), Some(&by), "expire");
            }
        }
    }

    pub fn rename_phone(&self, id: Option<&Value>, value: Option<&Value>) -> R<Value> {
        let mut st = self.st.lock().unwrap();
        let i = devices(&st.saved).iter().position(|d| strict(get(d, "id"), id)).ok_or_else(|| l("ui.bce21a87f6a9"))?;
        let name = clean_name(value);
        let d = &mut devices_mut(&mut st.saved)[i];
        let nn = if !name.is_empty() { json!(name) } else if truthy(get(d, "defaultName")) { d["defaultName"].clone() } else { json!("Android") };
        d["name"] = nn.clone();
        d["custom"] = json!(!name.is_empty());
        let d = d.clone();
        self.note(&mut st, "rename", Some(&d), json!({"label": label(&d), "by": "PC"}));
        self.persist_locked(&st)?;
        Ok(json!({"name": nn}))
    }

    pub fn set_pc_name(&self, value: Option<&Value>) -> R<String> {
        let name = clean_name(value);
        let n = {
            let mut st = self.st.lock().unwrap();
            st.saved.insert("pcName".into(), json!(name));
            st.name = if name.is_empty() { sc::hostname() } else { name.clone() };
            let n = st.name.clone();
            self.note(&mut st, "pc-rename", None, json!({"name": n}));
            self.persist_locked(&st)?;
            n
        };
        let cb = self.relay.lock().unwrap().on_pc_name.clone();
        if let Some(cb) = cb {
            cb(n.clone());
        }
        Ok(n)
    }

    pub fn android_owns_connections(&self) -> bool {
        !devices(&self.st.lock().unwrap().saved).is_empty()
    }
    pub fn assert_pc_connection_control(&self) -> R<()> {
        if self.android_owns_connections() {
            Err(l("ui.4b927d5fb8e2"))
        } else {
            Ok(())
        }
    }
    pub fn same_model(&self, name: Option<&Value>) -> bool {
        let model = clean_name(name);
        !model.is_empty() && devices(&self.st.lock().unwrap().saved).iter().any(|d| truthy(get(d, "defaultName")) && get(d, "defaultName").and_then(Value::as_str) == Some(&model))
    }

    fn addresses(&self, st: &State) -> Vec<String> {
        if self.hooks.network_addresses.is_some() && st.running {
            vec![st.host.clone()]
        } else {
            sc::status_addresses()
        }
    }

    fn status_locked(&self, st: &State) -> Value {
        let now = (self.now)();
        let d = devices(&st.saved);
        let phone = d.iter().find(|x| truthy(get(x, "main"))).or(d.first());
        let mut m = Map::new();
        m.insert("linked".into(), json!(phone.is_some()));
        let pick = |k: &str| phone.and_then(|p| get(p, k)).filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null);
        m.insert("lastSync".into(), pick("lastSync"));
        m.insert("lastSeen".into(), pick("lastSeen"));
        match phone {
            Some(p) => put_opt(&mut m, "phoneName", get(p, "name")),
            None => {
                m.insert("phoneName".into(), json!(""));
            }
        }
        m.insert("connectionOwner".into(), json!(if d.is_empty() { "pc" } else { "android" }));
        let op = match (&st.owner_pairing, &st.pair) {
            (Some(o), Some(p)) if now < p.expires => o.clone(),
            _ => Value::Null,
        };
        m.insert("ownerPairing".into(), op);
        m.insert("pcName".into(), json!(st.name));
        m.insert("hostName".into(), json!(sc::hostname()));
        m.insert("limit".into(), json!(self.max_phones));
        m.insert("expireDays".into(), num((st.expire_ms / 86400000.0).round()));
        m.insert("running".into(), json!(st.running));
        m.insert("port".into(), json!(st.port));
        m.insert("addresses".into(), json!(self.addresses(st)));
        m.insert("devices".into(), Value::Array(d.iter().map(|x| info(x, None)).collect()));
        m.insert("pairExpires".into(), st.pair.as_ref().filter(|p| p.expires != 0.0).map(|p| num(p.expires)).unwrap_or(Value::Null));
        Value::Object(m)
    }
    pub fn status(&self) -> Value {
        let st = self.st.lock().unwrap();
        self.status_locked(&st)
    }

    pub async fn bootstrap(self: &Arc<Self>, by_owner: bool, expected_install_id: Value) -> R<Value> {
        if !by_owner {
            self.assert_pc_connection_control()?;
        }
        self.start_boxed().await?;
        let mut st = self.st.lock().unwrap();
        st.owner_pairing = None;
        st.code_pair.clear();
        let token = b64url(&random_bytes(32));
        let expires = (self.now)() + TTL;
        st.pair = Some(Pair { token: token.clone(), expires, authority: if by_owner { "android" } else { "pc" }, expected_install_id });
        let addresses = self.addresses(&st);
        if addresses.is_empty() && st.host != "127.0.0.1" {
            return Err(l("ui.29328d1e5b94"));
        }
        Ok(json!({"v": PROTOCOL, "host": addresses.first().cloned().unwrap_or_else(|| "127.0.0.1".into()), "port": st.port,
                  "fp": st.fingerprint.clone().map(Value::String).unwrap_or(Value::Null), "token": token, "expires": num(expires), "name": st.name}))
    }

    pub async fn keys_qr(&self) -> R<Value> {
        let mut configs = Map::new();
        let mut files: Vec<&str> = Vec::new();
        for g in KEY_QR_GROUPS {
            for f in g.1.split('|') {
                if !files.contains(&f) {
                    files.push(f);
                }
            }
        }
        for f in files {
            let Ok(text) = std::fs::read_to_string(self.root.join(f)) else { continue };
            let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
            if let Ok(x) = portable_file(f, &v, self.secure.as_ref()) {
                configs.insert(f.to_string(), x);
            }
        }
        let (name, now) = (self.st.lock().unwrap().name.clone(), (self.now)());
        let p = key_qr_payload(&configs, &name, now);
        if p["count"].as_u64() == Some(0) {
            return Err(l("sync.keyqr.empty"));
        }
        let qr = sc::qr_data_url(p["text"].as_str().ok_or_else(|| l("sync.keyqr.empty"))?, "L", 2, 360).map_err(|_| l("sync.keyqr.big"))?;
        Ok(json!({"qr": qr, "count": p["count"], "groups": p["groups"], "expires": num(now + 60000.0)}))
    }

    pub async fn pairing(self: &Arc<Self>, by_owner: bool) -> R<Value> {
        let code = self.bootstrap(by_owner, Value::Null).await?;
        let text = stringify(&code);
        let mut st = self.st.lock().unwrap();
        let short = st.code_pair.create(code.clone());
        let expires = st.pair.as_ref().map(|p| p.expires).unwrap_or(0.0);
        let addresses = self.addresses(&st);
        let qr = sc::qr_data_url(&text, "M", 2, 340)?;
        if by_owner {
            st.owner_pairing = Some(json!({"shortCode": short, "qr": qr, "expires": num(expires)}));
        }
        Ok(json!({"shortCode": short, "code": text, "expires": num(expires), "addresses": addresses, "qr": qr}))
    }

    /// `revoke(id, {by, kind})`
    pub fn revoke(&self, id: &str, by: Option<&str>, kind: &str) -> R<()> {
        let snaps = {
            let mut st = self.st.lock().unwrap();
            let gone = devices(&st.saved).iter().find(|d| get(d, "id").and_then(Value::as_str) == Some(id)).cloned();
            if let Some(g) = &gone {
                let by = by.map(str::to_string).unwrap_or_else(|| l("ui.09c6b61b7c82"));
                self.note(&mut st, kind, Some(g), json!({"by": by, "label": label(g)}));
            }
            devices_mut(&mut st.saved).retain(|d| get(d, "id").and_then(Value::as_str) != Some(id));
            normalize(&mut st.saved);
            let (gone_snaps, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut st.snapshots).into_iter().partition(|(_, s)| s.device == id);
            st.snapshots = keep;
            st.intents.retain(|(_, i)| i.device != id);
            gone_snaps
        };
        for (_, s) in snaps {
            self.clean_snapshot(&s.directory);
        }
        self.persist()?;
        (self.hooks.on_change)();
        Ok(())
    }

    pub async fn kill(&self) -> R<()> {
        let ids: Vec<String> = devices(&self.st.lock().unwrap().saved).iter().map(dev_id).collect();
        let by = l("ui.1d420bdd239c");
        for id in ids {
            self.revoke(&id, Some(&by), "revoke")?;
        }
        {
            let mut st = self.st.lock().unwrap();
            st.history.clear();
            st.owner_pairing = None;
            st.code_pair.clear();
        }
        for n in ["lan-history.json", "lan-history.log", "lan-history.log.1", "mobile-state.json"] {
            let _ = std::fs::remove_file(self.root.join(n));
        }
        self.stop(true).await?;
        (self.hooks.on_change)();
        Ok(())
    }

    pub async fn unlink(&self) -> R<()> {
        let ids: Vec<String> = devices(&self.st.lock().unwrap().saved).iter().map(dev_id).collect();
        let by = l("ui.5f55d9bb4e88");
        for id in ids {
            self.revoke(&id, Some(&by), "revoke")?;
        }
        {
            let mut st = self.st.lock().unwrap();
            st.owner_pairing = None;
            st.code_pair.clear();
        }
        self.stop(true).await?;
        (self.hooks.on_change)();
        Ok(())
    }

    pub fn history(&self, limit: usize) -> Value {
        let st = self.st.lock().unwrap();
        let n = st.history.len();
        Value::Array(st.history[n.saturating_sub(limit)..].iter().rev().cloned().collect())
    }

    pub fn chart_cache_get(&self, p: &Value) -> R<Value> {
        Ok(self.st.lock().unwrap().chart_cache.get(p)?.unwrap_or(Value::Null))
    }

    pub fn name(&self) -> String {
        self.st.lock().unwrap().name.clone()
    }
    pub fn host(&self) -> String {
        self.st.lock().unwrap().host.clone()
    }
    pub fn saved_json(&self) -> Value {
        Value::Object(self.st.lock().unwrap().saved.clone())
    }

    // ------------------------------------------------------------ files

    fn safe_path(&self, name: &str) -> R<PathBuf> {
        if !allowed(name) {
            return Err("Invalid path".into());
        }
        let mut target = self.root.clone();
        for p in name.split('/') {
            target.push(p);
        }
        if !target.starts_with(&self.root) || target == self.root {
            return Err("Invalid path".into());
        }
        let mut p = target.clone();
        while p != self.root {
            let m = std::fs::symlink_metadata(&p).map_err(|e| format!("{e}, lstat '{}'", p.display()))?;
            if m.file_type().is_symlink() {
                return Err("Symbolic links are not syncable".into());
            }
            p = p.parent().map(Path::to_path_buf).unwrap_or(self.root.clone());
        }
        Ok(target)
    }

    fn small(&self, name: &str) -> bool {
        fn walk(dir: &Path, files: &mut u64, bytes: &mut u64) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    walk(&e.path(), files, bytes);
                } else if ft.is_file() {
                    // a pack counts as the month files it is sent as
                    *files += if penny_core::history_store::is_pack(&e.file_name().to_string_lossy()) { penny_core::history_store::packed_months(dir) } else { 1 };
                    *bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
                }
                if *files > LIGHT_FILES || *bytes > LIGHT_BYTES {
                    return;
                }
            }
        }
        let (mut f, mut b) = (0, 0);
        walk(&self.root.join(name), &mut f, &mut b);
        f <= LIGHT_FILES && b <= LIGHT_BYTES
    }

    /// `manifest(directory)` -> [(entry json, frozen path)]
    fn manifest(&self, directory: &Path) -> R<(Vec<(Value, PathBuf)>, Vec<String>)> {
        let mut skipped = Vec::new();
        let mut result = Vec::new();
        let mut total: u64 = 0;
        let mut stack: Vec<String> = Vec::new();
        self.visit("", directory, &mut skipped, &mut result, &mut total, &mut stack)?;
        Ok((result, skipped))
    }

    fn visit(&self, rel: &str, directory: &Path, skipped: &mut Vec<String>, result: &mut Vec<(Value, PathBuf)>, total: &mut u64, _s: &mut Vec<String>) -> R<()> {
        let folder = if rel.is_empty() { self.root.clone() } else { self.root.join(rel.replace('/', "\\")) };
        let rd = std::fs::read_dir(&folder).map_err(|e| format!("{e}, scandir '{}'", folder.display()))?;
        // packed daily months go out as the month files the phone reads (the stores: chart-history-v1 and broker-history/<source>/chart-history-v1)
        let plain = if rel.contains("chart-history-v1/") && folder.join("index.json").is_file() {
            match penny_core::history_store::unpacked(&folder) {
                Ok(p) => p,
                Err(_) => return Ok(()), // an unreadable series: the phone asks for its candles
            }
        } else {
            None
        };
        let packed = plain.is_some();
        if let Some((index, months)) = plain {
            for (file, data) in months.into_iter().chain([("index.json".to_string(), index.into_bytes())]) {
                let name = format!("{rel}/{file}");
                let frozen = directory.join(sha256_hex(name.as_bytes()));
                std::fs::write(&frozen, &data).map_err(|e| e.to_string())?;
                *total += data.len() as u64;
                if *total > 2 * 1024 * 1024 * 1024 || result.len() >= 20000 {
                    return Err(l("ui.7df00cd2e780"));
                }
                result.push((json!({"path": name, "size": data.len(), "sha256": sha256_hex(&data)}), frozen));
            }
        }
        for e in rd.flatten() {
            let en = e.file_name().to_string_lossy().into_owned();
            if penny_core::history_store::is_pack(&en) || packed && en == "index.json" {
                continue;
            }
            let name = if rel.is_empty() { en.clone() } else { format!("{rel}/{en}") };
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() && rel.is_empty() && HEAVY.contains(&en.as_str()) && !self.small(&en) {
                skipped.push(en);
                continue;
            }
            if ft.is_dir() && (!rel.is_empty() || ROOTS.contains(&en.as_str())) {
                self.visit(&name, directory, skipped, result, total, _s)?;
            } else if ft.is_file() && allowed(&name) {
                let absolute = self.safe_path(&name)?;
                let frozen = directory.join(sha256_hex(name.as_bytes()));
                std::fs::copy(&absolute, &frozen).map_err(|e| e.to_string())?;
                let size = std::fs::metadata(&frozen).map_err(|e| e.to_string())?.len();
                if size > 512 * 1024 * 1024 {
                    return Err(format!("{}{name}", l("ui.48d4fa324be6")));
                }
                *total += size;
                if *total > 2 * 1024 * 1024 * 1024 || result.len() >= 20000 {
                    return Err(l("ui.7df00cd2e780"));
                }
                let hash = {
                    use sha2::Digest as _;
                    use std::io::Read as _;
                    let mut h = sha2::Sha256::new();
                    let mut f = std::fs::File::open(&frozen).map_err(|e| e.to_string())?;
                    let mut buf = vec![0u8; 65536];
                    loop {
                        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
                        if n == 0 {
                            break;
                        }
                        h.update(&buf[..n]);
                    }
                    super::sec_common::hex(&h.finalize())
                };
                result.push((json!({"path": name, "size": size, "sha256": hash}), frozen));
            }
        }
        Ok(())
    }

    /// `snapshot()` -> (result json, directory, files)
    async fn snapshot(&self) -> R<(Value, PathBuf, Vec<(Value, PathBuf)>)> {
        let directory = self.snapshot_root.join(random_uuid());
        std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let r = self.snapshot_inner(&directory).await;
        if r.is_err() {
            self.clean_snapshot(&directory);
        }
        r.map(|(v, f)| (v, directory, f))
    }

    async fn snapshot_inner(&self, directory: &Path) -> R<(Value, Vec<(Value, PathBuf)>)> {
        let (files, mut skipped) = self.manifest(directory)?;
        let mut configs = Map::new();
        for (f, frozen) in &files {
            let Some(p) = f["path"].as_str() else { continue };
            if p.contains('/') || !p.ends_with(".json") || f["size"].as_u64().unwrap_or(0) > 16 * 1024 * 1024 {
                continue;
            }
            let parsed = std::fs::read_to_string(frozen).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
            match parsed.map(|v| portable_file(p, &v, self.secure.as_ref())) {
                Some(Ok(v)) => {
                    configs.insert(p.to_string(), v);
                }
                _ => skipped.push(p.to_string()),
            }
        }
        let (mut mobile, mut mobile_at): (Option<Value>, f64) = (Some(Value::Null), 0.0);
        if let Some(m) = read_json(&self.root.join("mobile-state.json")) {
            if !m.is_null() {
                mobile = get(&m, "state").cloned();
                let n = get(&m, "updatedAt").map(js_number).unwrap_or(f64::NAN);
                mobile_at = if n.is_nan() { 0.0 } else { n };
            }
        }
        let watch = (self.hooks.watch_outbox)().await.unwrap_or(Value::Null);
        let browser = (self.hooks.browser)().await?;
        let (name, now) = (self.st.lock().unwrap().name.clone(), (self.now)());
        let mut m = Map::new();
        m.insert("protocol".into(), json!(PROTOCOL));
        m.insert("version".into(), json!("2.4.0"));
        m.insert("pcName".into(), json!(name));
        m.insert("createdAt".into(), num(now));
        m.insert("configs".into(), Value::Object(configs));
        m.insert("browser".into(), browser);
        put_opt(&mut m, "mobile", mobile.as_ref());
        m.insert("mobileAt".into(), num(mobile_at));
        m.insert("files".into(), Value::Array(files.iter().map(|(v, _)| v.clone()).collect()));
        if truthy(Some(&watch)) {
            m.insert("watchSync".into(), watch);
        }
        m.insert("skipped".into(), json!(skipped));
        self.st.lock().unwrap().skipped = skipped;
        Ok((Value::Object(m), files))
    }

    // ------------------------------------------------------------ HTTP

    fn precheck(&self, remote: &str) -> Option<HttpRes> {
        if !sc::is_private(remote) {
            return Some(res(403, &json!({"error": "LAN only"})));
        }
        if !(self.hooks.access)() {
            return Some(res(423, &json!({"error": "PC is locked"})));
        }
        let now = (self.now)();
        let mut st = self.st.lock().unwrap();
        let mut rate = st.requests.get(remote).copied().unwrap_or((now, 0));
        if now - rate.0 > 60000.0 {
            rate = (now, 0);
        }
        rate.1 += 1;
        if rate.1 > 2400 {
            if st.requests.contains_key(remote) {
                st.requests.insert(remote.to_string(), rate);
            }
            return Some(res(429, &json!({"error": "Rate limit"})));
        }
        st.requests.insert(remote.to_string(), rate);
        None
    }

    async fn handle(self: Arc<Self>, req: HttpReq) -> HttpRes {
        match self.handle_inner(&req).await {
            Ok(r) => r,
            Err(e) => res(400, &json!({"error": e})),
        }
    }

    fn device(&self, id: &str) -> Option<Value> {
        devices(&self.st.lock().unwrap().saved).iter().find(|d| get(d, "id").and_then(Value::as_str) == Some(id)).cloned()
    }
    fn with_device<T>(&self, st: &mut State, id: &str, f: impl FnOnce(&mut Value) -> T) -> Option<T> {
        devices_mut(&mut st.saved).iter_mut().find(|d| get(d, "id").and_then(Value::as_str) == Some(id)).map(f)
    }
    fn device_list(&self, me: &str) -> Value {
        Value::Array(devices(&self.st.lock().unwrap().saved).iter().map(|d| info(d, Some(me))).collect())
    }

    async fn handle_inner(self: &Arc<Self>, req: &HttpReq) -> R<HttpRes> {
        let now = (self.now)();
        let body = String::from_utf8_lossy(&req.body).into_owned();
        let url = url::Url::parse("https://localhost").unwrap().join(&req.url).map_err(|_| "Invalid URL".to_string())?;
        let path = url.path().to_string();
        let q = |k: &str| url.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
        let peer = req.remote.clone();
        let m = req.method.as_str();

        if path.starts_with("/pair-code/") {
            {
                let st = self.st.lock().unwrap();
                if st.pair.as_ref().is_none_or(|p| now >= p.expires) {
                    return Ok(res(410, &json!({"error": l("ui.f51893d8eecf")})));
                }
            }
            if len16(&body) > 4096 {
                return Ok(res(413, &json!({"error": "Too large"})));
            }
            let r: Result<Value, (String, Option<u16>)> = (|| {
                let mut st = self.st.lock().unwrap();
                let pe = |e: super::pair_code::PairError| (e.message, e.status);
                if path == "/pair-code/discover" && m == "GET" {
                    return st.code_pair.discover().map_err(pe);
                }
                if path == "/pair-code/start" && m == "POST" {
                    let p = json_parse(&body).map_err(|e| (e, None))?;
                    return st.code_pair.begin(&p, &peer).map_err(pe);
                }
                if path == "/pair-code/finish" && m == "POST" {
                    let p = json_parse(&body).map_err(|e| (e, None))?;
                    return st.code_pair.finish(&p, &peer).map_err(pe);
                }
                Err(("\u{0}404".into(), None))
            })();
            return Ok(match r {
                Ok(v) => res(200, &v),
                Err((e, _)) if e == "\u{0}404" => res(404, &json!({"error": "Not found"})),
                Err((e, s)) => res(s.unwrap_or(400), &json!({"error": e})),
            });
        }

        if path == "/pair" && m == "POST" {
            return self.pair_request(&body, &peer, now).await;
        }

        // ---- signed requests
        let did = req.header("x-penny-device").unwrap_or("").to_string();
        let device = req.header("x-penny-device").and_then(|_| self.device(&did));
        let time = req.header("x-penny-time").unwrap_or("").to_string();
        let nonce = req.header("x-penny-nonce").unwrap_or("").to_string();
        let sign = req.header("x-penny-sign").map(|s| json!(s));
        let time_ok = time.len() == 13 && time.bytes().all(|c| c.is_ascii_digit()) && (now - time.parse::<f64>().unwrap_or(f64::NAN)).abs() <= 60000.0;
        let nonce_ok = nonce.len() == 32 && nonce.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
        let Some(device) = device.filter(|_| time_ok && nonce_ok) else {
            return Ok(res(401, &json!({"error": "Authentication required"})));
        };
        let did = dev_id(&device);
        {
            let mut st = self.st.lock().unwrap();
            st.nonces.retain(|(_, t)| now - *t <= 120000.0);
            let key = format!("{did}:{nonce}");
            if st.nonces.iter().any(|(n, _)| *n == key) {
                return Ok(res(401, &json!({"error": "Invalid or replayed request"})));
            }
            let secret = self.unseal(device.get("secret").unwrap_or(&Value::Null))?;
            if !constant(sign.as_ref(), &signature(&secret, m, &req.url, &time, &nonce, &body)) {
                return Ok(res(401, &json!({"error": "Invalid or replayed request"})));
            }
            st.nonces.push((key, now));
            self.with_device(&mut st, &did, |d| d["lastSeen"] = num(now));
        }
        let is_main = || self.device(&did).is_some_and(|d| truthy(get(&d, "main")));
        let cur = || self.device(&did).unwrap_or_else(|| device.clone());

        if path == "/chart-cache" && m == "POST" {
            let p = json_parse(&body)?;
            let cached = {
                let mut st = self.st.lock().unwrap();
                st.chart_cache.validate(&p)?;
                if truthy(prop(&p, "put")?) {
                    st.chart_cache.put(&p, json!(did))?;
                    return Ok(res(200, &json!({"ok": true})));
                }
                st.chart_cache.get(&p)?
            };
            if let Some(c) = cached {
                return Ok(res(200, &c));
            }
            return Ok(res(200, &(self.hooks.market)("chartCache".into(), p).await?));
        }
        if path == "/owner/pairing" && m == "POST" {
            if !is_main() {
                return Ok(res(403, &json!({"error": l("ui.41787ff3637c")})));
            }
            let r = self.pairing(true).await?;
            return Ok(res(200, &json!({"ok": true, "expires": r["expires"]})));
        }
        if path == "/relay-info" && m == "POST" {
            let h = self.relay.lock().unwrap().on_relay_info.clone();
            let Some(h) = h else { return Ok(res(501, &json!({"error": l("ui.ee6c68ffd8a9")}))) };
            return Ok(res(200, &h().await?));
        }
        if path == "/relay" && m == "POST" {
            let p = json_parse(&body)?;
            let h = self.relay.lock().unwrap().on_relay.clone();
            let Some(h) = h else { return Ok(res(501, &json!({"error": l("ui.ee6c68ffd8a9")}))) };
            return Ok(res(200, &h(p).await?));
        }
        if path == "/revoke-self" && m == "POST" {
            self.revoke(&did, Some(&l("ui.805f1b144d3a")), "revoke")?;
            return Ok(res(200, &json!({"ok": true})));
        }
        if path == "/order/prepare" && m == "POST" {
            return self.order_prepare(&body, &did, now).await;
        }
        if path == "/order/commit" && m == "POST" {
            let p = json_parse(&body)?;
            let id = prop(&p, "id")?.and_then(Value::as_str).map(str::to_string);
            let confirmed = prop(&p, "confirmed")? == Some(&json!(true));
            let mut st = self.st.lock().unwrap();
            let pos = id.as_ref().and_then(|id| st.intents.iter().position(|(k, _)| k == id));
            let ok = pos.is_some_and(|i| st.intents[i].1.device == did && st.intents[i].1.expires >= now) && confirmed;
            if !ok {
                return Ok(res(400, &json!({"error": l("ui.865cca255708")})));
            }
            // Consume BEFORE anything else; 3.3.40 (user): real orders are switched off, the phone gets a plain error
            st.intents.remove(pos.unwrap());
            return Ok(res(400, &json!({"error": "error"})));
        }
        if path == "/market" && m == "POST" {
            let p = json_parse(&body)?;
            let methods = ["candles", "quotes", "accounts", "journal", "alerts", "alertToggle", "orderAccounts", "openOrders", "financial", "tossGet"];
            let method = prop(&p, "method")?;
            let args = prop(&p, "args")?;
            let meth = method.and_then(Value::as_str).filter(|x| methods.contains(x));
            let (Some(meth), Some(args)) = (meth, args.filter(|a| truthy(Some(a)) && (a.is_object() || a.is_array()))) else {
                return Ok(res(400, &json!({"error": "Allowed market method required"})));
            };
            let a = |k: &str| get(args, k);
            if meth == "tossGet" && !toss_proxy_path(&if truthy(a("path")) { js_string(&args["path"]) } else { String::new() }) {
                return Ok(res(400, &json!({"error": "Invalid Toss path"})));
            }
            const SYM: &str = r"^[A-Za-z0-9._-]{1,40}$";
            if meth == "candles" && (!test(SYM, a("symbol")) || !a("interval").and_then(Value::as_str).is_some_and(|i| ["1m", "5m", "15m", "1h", "4h", "1d", "1w", "1M"].contains(&i))) {
                return Ok(res(400, &json!({"error": "Invalid symbol or interval"})));
            }
            if meth == "financial" && !re(r"^[A-Za-z0-9.^_-]{1,20}$").is_match(&if truthy(a("symbol")) { js_string(&args["symbol"]) } else { String::new() }) {
                return Ok(res(400, &json!({"error": "Invalid financial symbol"})));
            }
            if meth == "quotes" && !a("symbols").and_then(Value::as_array).is_some_and(|s| s.len() <= 100 && s.iter().all(|x| test(SYM, Some(x)))) {
                return Ok(res(400, &json!({"error": "Invalid symbols"})));
            }
            if meth == "alertToggle"
                && (!a("enabled").is_some_and(Value::is_boolean) || ["workspaceId", "paneId", "id"].iter().any(|k| !matches!(a(k), Some(Value::String(s)) if len16(s) <= 120)))
            {
                return Ok(res(400, &json!({"error": "Invalid alert toggle"})));
            }
            if meth == "openOrders"
                && (!a("provider").and_then(Value::as_str).is_some_and(|p| ["toss", "kis", "kiwoom", "ls"].contains(&p)) || !matches!(a("accountId"), Some(Value::String(s)) if len16(s) <= 80))
            {
                return Ok(res(400, &json!({"error": "Invalid account"})));
            }
            return Ok(res(200, &(self.hooks.market)(meth.to_string(), args.clone()).await?));
        }
        if path == "/snapshot" && m == "GET" {
            if self.busy.swap(true, Ordering::SeqCst) {
                return Ok(res(409, &json!({"error": "A snapshot is already being prepared"})));
            }
            let r = self.snapshot().await;
            let out = (|| {
                let (mut data, directory, files) = r?;
                let id = random_uuid();
                data["snapshotId"] = json!(id);
                let old = {
                    let mut st = self.st.lock().unwrap();
                    let (old, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut st.snapshots).into_iter().partition(|(_, s)| s.expires < now || s.device == did);
                    st.snapshots = keep;
                    old
                };
                for (_, s) in old {
                    self.clean_snapshot(&s.directory);
                }
                // 4.0.16: a manifest row without path / size / sha256 is left out instead of a panic (= app exit, panic = "abort")
                let map = files.into_iter().filter_map(|(v, fz)| Some((v["path"].as_str()?.to_string(), (fz, v["size"].as_u64()?, v["sha256"].as_str()?.to_string())))).collect();
                self.st.lock().unwrap().snapshots.push((id, Snap { directory, device: did.clone(), files: map, expires: now + 30.0 * 60000.0 }));
                Ok::<_, String>(res(200, &data))
            })();
            self.busy.store(false, Ordering::SeqCst);
            return out;
        }
        if path == "/file" && m == "GET" {
            let sid = q("snapshot");
            let name = q("path");
            let off_raw = q("offset").filter(|s| !s.is_empty());
            let offset = off_raw.map(|s| js_number(&json!(s))).unwrap_or(0.0);
            let entry = {
                let st = self.st.lock().unwrap();
                sid.as_ref().and_then(|sid| st.snapshots.iter().find(|(k, _)| k == sid)).and_then(|(_, s)| {
                    let e = name.as_ref().and_then(|n| s.files.get(n))?;
                    Some((e.clone(), s.device.clone(), s.expires))
                })
            };
            let Some(((frozen, size, hash), owner, expires)) = entry.filter(|(e, owner, expires)| *owner == did && *expires >= now && offset.fract() == 0.0 && offset >= 0.0 && offset <= e.1 as f64)
            else {
                return Ok(res(400, &json!({"error": "Invalid file request"})));
            };
            let _ = (owner, expires);
            let off = offset as u64;
            let n = CHUNK.min(size - off) as usize;
            let mut data = vec![0u8; n];
            let read = {
                use std::io::{Read as _, Seek as _, SeekFrom};
                let mut f = std::fs::File::open(&frozen).map_err(|e| format!("{e}, open '{}'", frozen.display()))?;
                f.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
                let mut got = 0;
                while got < n {
                    let k = f.read(&mut data[got..]).map_err(|e| e.to_string())?;
                    if k == 0 {
                        break;
                    }
                    got += k;
                }
                got
            };
            return Ok(res(200, &json!({"path": name, "offset": off, "data": b64(&data[..read]), "size": size, "sha256": hash})));
        }
        if path == "/secrets" && m == "POST" {
            if len16(&body) > 65536 {
                return Ok(res(413, &json!({"error": "Too large"})));
            }
            let plan = validate_secrets(&json_parse(&body)?)?;
            if self.secret_busy.swap(true, Ordering::SeqCst) {
                return Ok(res(409, &json!({"error": l("ui.ae9f11b1557e")})));
            }
            let r = self.secrets_request(plan, &did).await;
            self.secret_busy.store(false, Ordering::SeqCst);
            return r;
        }
        if path == "/mobile" && m == "POST" {
            let raw = json_parse(&body)?;
            let stamp = prop(&raw, "modifiedAt")?.map(js_number).unwrap_or(f64::NAN);
            let at = if stamp.is_finite() && stamp > 0.0 && stamp <= now + 60000.0 { stamp.floor() } else { now };
            let mobile = validate_mobile(&raw)?;
            let tmp = self.root.join(format!("mobile-state-{}.tmp", random_uuid()));
            std::fs::write(&tmp, stringify(&json!({"updatedAt": num(at), "device": did, "state": mobile}))).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, self.root.join("mobile-state.json")).map_err(|e| e.to_string())?;
            (self.hooks.on_mobile)(mobile).await?;
            {
                let mut st = self.st.lock().unwrap();
                self.with_device(&mut st, &did, |d| d["lastSync"] = num(now));
                let d = self.with_device(&mut st, &did, |d| d.clone()).unwrap_or_else(|| device.clone());
                self.note(&mut st, "push", Some(&d), json!({}));
                self.persist_locked(&st)?;
            }
            (self.hooks.on_change)();
            return Ok(res(200, &json!({"ok": true, "updatedAt": num(now)})));
        }
        if path == "/complete" && m == "POST" {
            let gone = {
                let mut st = self.st.lock().unwrap();
                let (gone, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut st.snapshots).into_iter().partition(|(_, s)| s.device == did);
                st.snapshots = keep;
                gone
            };
            for (_, s) in gone {
                self.clean_snapshot(&s.directory);
            }
            {
                let mut st = self.st.lock().unwrap();
                self.with_device(&mut st, &did, |d| d["lastSync"] = num(now));
                let d = self.with_device(&mut st, &did, |d| d.clone()).unwrap_or_else(|| device.clone());
                self.note(&mut st, "sync", Some(&d), json!({}));
                self.persist_locked(&st)?;
            }
            (self.hooks.on_change)();
            return Ok(res(200, &json!({"ok": true})));
        }
        if path == "/devices" && m == "GET" {
            let st = self.st.lock().unwrap();
            return Ok(res(
                200,
                &json!({"pc": st.name, "limit": self.max_phones, "expireDays": num((st.expire_ms / 86400000.0).round()), "me": did,
                        "devices": devices(&st.saved).iter().map(|d| info(d, Some(&did))).collect::<Vec<_>>()}),
            ));
        }
        if path == "/devices/revoke" && m == "POST" {
            if !is_main() {
                return Ok(res(403, &json!({"error": l("ui.2963da783187")})));
            }
            let p = json_parse(&body)?;
            let pid = prop(&p, "id")?;
            let target = devices(&self.st.lock().unwrap().saved).iter().find(|d| strict(get(d, "id"), pid)).cloned();
            let Some(target) = target.filter(|t| dev_id(t) != did) else { return Ok(res(400, &json!({"error": l("ui.5fae06b10b69")}))) };
            let me = cur();
            self.revoke(&dev_id(&target), Some(&format!("{} · {}", label(&me), str_of(get(&me, "name")))), "revoke")?;
            return Ok(res(200, &json!({"devices": self.device_list(&did)})));
        }
        if path == "/devices/rename" && m == "POST" {
            let p = json_parse(&body)?;
            let pid = prop(&p, "id")?;
            let target_id = if !truthy(pid) || strict(pid, Some(&json!(did))) {
                Some(did.clone())
            } else {
                devices(&self.st.lock().unwrap().saved).iter().find(|d| strict(get(d, "id"), pid)).map(dev_id)
            };
            let Some(tid) = target_id else { return Ok(res(400, &json!({"error": l("ui.bce21a87f6a9")}))) };
            if tid != did && !is_main() {
                return Ok(res(403, &json!({"error": l("ui.d3f875c95246")})));
            }
            let name = clean_name(prop(&p, "name")?);
            let me = cur();
            let mut by = Map::new();
            {
                let mut st = self.st.lock().unwrap();
                let t = self.with_device(&mut st, &tid, |d| {
                    let nn = if !name.is_empty() { json!(name) } else if truthy(get(d, "defaultName")) { d["defaultName"].clone() } else { json!("Android") };
                    d["name"] = nn;
                    d["custom"] = json!(!name.is_empty());
                    d.clone()
                });
                if let Some(t) = t {
                    by.insert("label".into(), json!(label(&t)));
                    // `by: device.name` is read after the rename (the requesting device may be the target)
                    put_opt(&mut by, "by", if tid == did { get(&t, "name") } else { get(&me, "name") });
                    self.note(&mut st, "rename", Some(&t), Value::Object(by));
                }
                self.persist_locked(&st)?;
            }
            (self.hooks.on_change)();
            return Ok(res(200, &json!({"devices": self.device_list(&did)})));
        }
        if path == "/devices/main" && m == "POST" {
            if !is_main() {
                return Ok(res(403, &json!({"error": l("ui.ff9c8088fb33")})));
            }
            let p = json_parse(&body)?;
            let pid = prop(&p, "id")?;
            let target = devices(&self.st.lock().unwrap().saved).iter().find(|d| strict(get(d, "id"), pid)).map(dev_id);
            let Some(tid) = target.filter(|t| *t != did) else { return Ok(res(400, &json!({"error": l("ui.49c1709f2aa1")}))) };
            let me = cur();
            let mut from = Map::new();
            put_opt(&mut from, "from", get(&me, "name"));
            {
                let mut st = self.st.lock().unwrap();
                self.with_device(&mut st, &did, |d| d["main"] = json!(false));
                self.with_device(&mut st, &tid, |d| d["main"] = json!(true));
                normalize(&mut st.saved);
                // 4.0.16: the device can go between the two locks (unpaired meanwhile): an error, not a panic
                let Some(t) = self.with_device(&mut st, &tid, |d| d.clone()) else { return Ok(res(400, &json!({"error": l("ui.49c1709f2aa1")}))) };
                self.note(&mut st, "main", Some(&t), Value::Object(from));
                self.persist_locked(&st)?;
            }
            (self.hooks.on_change)();
            return Ok(res(200, &json!({"devices": self.device_list(&did)})));
        }
        if path == "/history" && m == "GET" {
            let n = q("limit").map(|s| js_number(&json!(s))).unwrap_or(0.0);
            let n = if n.is_nan() || n == 0.0 { 100.0 } else { n };
            let limit = n.max(1.0).min(200.0);
            let st = self.st.lock().unwrap();
            let len = st.history.len() as f64;
            // slice(-limit): a fractional limit is truncated by slice
            let start = (len - limit.trunc()).max(0.0) as usize;
            return Ok(res(200, &json!({"history": st.history[start..].iter().rev().cloned().collect::<Vec<_>>()})));
        }
        Ok(res(404, &json!({"error": "Not found"})))
    }

    async fn pair_request(self: &Arc<Self>, body: &str, peer: &str, now: f64) -> R<HttpRes> {
        let mut st = self.st.lock().unwrap();
        let owns = !devices(&st.saved).is_empty();
        if owns && st.pair.as_ref().is_some_and(|p| p.authority != "android") {
            return Ok(res(403, &json!({"error": l("ui.28ca8708efc6")})));
        }
        let mut attempt = st.pair_attempts.get(peer).copied().unwrap_or((0, 0.0));
        if attempt.1 > now {
            return Ok(res(429, &json!({"error": l("ui.e44648645375"), "retryAfter": num(((attempt.1 - now) / 1000.0).ceil())})));
        }
        if attempt.1 != 0.0 {
            attempt = (0, 0.0);
            if st.pair_attempts.contains_key(peer) {
                st.pair_attempts.insert(peer.to_string(), attempt);
            }
        }
        let p = json_parse(body)?;
        if let Some(exp) = st.pair.as_ref().map(|x| x.expected_install_id.clone()).filter(|e| truthy(Some(e))) {
            if !strict(prop(&p, "installId")?, Some(&exp)) {
                return Ok(res(403, &json!({"error": l("ui.801fb96498cd")})));
            }
        }
        let valid = match &st.pair {
            Some(x) if now <= x.expires => {
                let token = x.token.clone();
                constant(prop(&p, "token")?, &token)
            }
            _ => false,
        };
        if !valid {
            attempt.0 += 1;
            if attempt.0 >= 5 {
                attempt.1 = now + 300000.0;
            }
            st.pair_attempts.insert(peer.to_string(), attempt);
            return Ok(if attempt.1 != 0.0 {
                res(429, &json!({"error": l("ui.e44648645375")}))
            } else {
                res(401, &json!({"error": "Pairing code expired or already used"}))
            });
        }
        let pname = match prop(&p, "name")? {
            Some(Value::String(s)) if len16(s) <= 80 => s.clone(),
            _ => return Ok(res(400, &json!({"error": "Invalid device"}))),
        };
        let pinstall = prop(&p, "installId")?.cloned();
        let model = clean_name(Some(&json!(pname)));
        let devs = devices(&st.saved).clone();
        let same_install = matches!(&pinstall, Some(Value::String(_))) && devs.iter().any(|d| strict(get(d, "installId"), pinstall.as_ref()));
        let has_model = |d: &&Value| truthy(get(d, "defaultName")) && get(d, "defaultName").and_then(Value::as_str) == Some(&model);
        let again = same_install || (!model.is_empty() && devs.iter().any(|d| has_model(&d)));
        if !again && devs.len() >= self.max_phones {
            let reason = format!("{}{}{}", l("ui.a60193425e81"), self.max_phones, l("ui.241e55d703c1"));
            self.note(&mut st, "rejected", Some(&json!({"id": "-", "name": pname})), json!({"reason": reason}));
            return Ok(res(409, &json!({"error": format!("{}{}{}", l("ui.da8f7b671a11"), self.max_phones, l("ui.526341d755dc"))})));
        }
        st.pair = None;
        st.owner_pairing = None;
        st.code_pair.clear();
        st.pair_attempts.remove(peer);
        let secret = b64(&random_bytes(32));
        let install = match &pinstall {
            Some(Value::String(s)) if re("^[A-Za-z0-9-]{8,64}$").is_match(s) => s.clone(),
            _ => String::new(),
        };
        let known = if install.is_empty() { None } else { devs.iter().find(|d| get(d, "installId").and_then(Value::as_str) == Some(&install)).map(dev_id) };
        let stale = if known.is_none() && again && !model.is_empty() {
            let mut c: Vec<&Value> = devs.iter().filter(|d| has_model(d)).collect();
            c.sort_by(|a, b| (n_or0(get(a, "lastSeen")) - n_or0(get(b, "lastSeen"))).partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal));
            c.first().map(|d| dev_id(d))
        } else {
            None
        };
        let matched = known.clone().or(stale.clone());
        let sealed = self.seal(&secret)?;
        let id = match &matched {
            Some(id) => id.clone(),
            None => {
                let id = random_uuid();
                let nm = if model.is_empty() { "Android".to_string() } else { model.clone() };
                devices_mut(&mut st.saved).push(json!({"id": id, "name": nm, "secret": "", "pairedAt": num(now), "lastSync": null, "installId": install}));
                id
            }
        };
        let fresh = matched.is_none();
        self.with_device(&mut st, &id, |d| {
            d["secret"] = json!(sealed);
            d["lastSeen"] = num(now);
            if stale.is_some() && !install.is_empty() {
                d["installId"] = json!(install);
            }
            if fresh {
                d["defaultName"] = json!(if model.is_empty() { "Android".to_string() } else { model.clone() });
            } else if !truthy(get(d, "custom")) && !model.is_empty() {
                d["name"] = json!(model);
            }
        });
        normalize(&mut st.saved);
        let Some(d) = self.with_device(&mut st, &id, |d| d.clone()) else { return Err("pairing: device not found".into()) };
        self.note(&mut st, if fresh { "pair" } else { "repair" }, Some(&d), json!({"label": label(&d)}));
        self.persist_locked(&st)?;
        let name = st.name.clone();
        drop(st);
        (self.hooks.on_change)();
        Ok(res(200, &json!({"id": id, "secret": secret, "name": name, "serverTime": num(now)})))
    }

    async fn order_prepare(self: &Arc<Self>, body: &str, did: &str, now: f64) -> R<HttpRes> {
        let input = json_parse(body)?;
        let provider = prop(&input, "provider")?.and_then(Value::as_str).filter(|p| ["toss", "kis", "kiwoom", "ls"].contains(p)).map(str::to_string);
        let Some(provider) = provider else { return Ok(res(400, &json!({"error": l("ui.86150b7f1c54")}))) };
        let accounts = (self.hooks.market)("orderAccounts".into(), json!({})).await?;
        let list = match get(&accounts, "accounts") {
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err("accounts.accounts.find is not a function".into()),
            None => return Err(if accounts.is_null() { null_read("accounts") } else { undef_read("find") }),
        };
        let account = list
            .iter()
            .find(|a| get(a, "provider").and_then(Value::as_str) == Some(&provider) && strict(get(a, "id"), get(&input, "accountId")) && truthy(get(a, "ready")))
            .cloned()
            .ok_or_else(|| l("ui.8da3b80fa3be"))?;
        if !truthy(get(&account, "demo")) && !truthy(get(&account, "live")) {
            return Err(l("ui.8e28ff2dddce"));
        }
        let order = if provider == "toss" {
            let mut i = input.as_object().cloned().unwrap_or_default();
            i.insert("accountSeq".into(), account.get("id").cloned().unwrap_or(Value::Null));
            validate_toss_order(&Value::Object(i))?
        } else {
            validate_broker_order(&input)?
        };
        let symbol = order["symbol"].as_str().ok_or_else(|| "Invalid order".to_string())?.to_string();
        let quotes = (self.hooks.market)("quotes".into(), json!({"symbols": [symbol]})).await?;
        let data = get(&quotes, "data");
        let rows: Vec<Value> = match data {
            Some(Value::Array(a)) => a.clone(),
            Some(d) => get(d, "prices").and_then(Value::as_array).cloned().unwrap_or_default(),
            None if quotes.is_null() => return Err(null_read("data")),
            None => Vec::new(),
        };
        let q = rows.iter().find(|q| get(q, "symbol").and_then(Value::as_str) == Some(&symbol));
        let rp = q.and_then(|q| get(q, "lastPrice").filter(|v| !v.is_null()).or(get(q, "price")));
        let reference = rp.map(js_number).unwrap_or(f64::NAN);
        if !reference.is_finite() || reference <= 0.0 {
            return Err(l("ui.84dfaefd6ec5"));
        }
        let ot = order["orderType"].as_str().ok_or_else(|| "Invalid order".to_string())?.to_string();
        let quantity = js_number(&order["quantity"]);
        let price = if ot == "LIMIT" { js_number(&order["price"]) } else { reference };
        let limit = if truthy(get(&account, "limitKrw")) { js_number(&account["limitKrw"]) } else { 9007199254740991.0 };
        if quantity > 1000000.0 || price * quantity * (if ot == "MARKET" { 1.3 } else { 1.0 }) > limit {
            return Err(l("ui.558e69b7b87a"));
        }
        let mut st = self.st.lock().unwrap();
        st.intents.retain(|(_, i)| i.expires >= now);
        if st.intents.len() >= 100 {
            return Err(l("ui.778a843f5bad"));
        }
        let id = random_uuid();
        let mut s = Map::new();
        s.insert("id".into(), json!(id));
        s.insert("expires".into(), num(now + 60000.0));
        s.insert("provider".into(), json!(provider));
        put_opt(&mut s, "accountId", get(&account, "id"));
        put_opt(&mut s, "account", get(&account, "label"));
        s.insert("demo".into(), json!(truthy(get(&account, "demo"))));
        s.insert("symbol".into(), json!(symbol));
        s.insert("side".into(), order["side"].clone());
        s.insert("orderType".into(), json!(ot));
        s.insert("quantity".into(), num(quantity));
        s.insert("price".into(), num(price));
        s.insert("referencePrice".into(), num(reference));
        s.insert("estimated".into(), num(price * quantity));
        s.insert("currency".into(), json!(if re(r"^\d{6}$").is_match(&symbol) { "KRW" } else { "USD" }));
        let mut ord = order.as_object().cloned().unwrap_or_default();
        ord.insert("accountSeq".into(), account.get("id").cloned().unwrap_or(Value::Null));
        ord.insert("provider".into(), json!(provider));
        ord.insert("referencePrice".into(), num(reference));
        ord.insert("intentId".into(), json!(id));
        st.intents.push((id, Intent { device: did.to_string(), expires: now + 60000.0, order: Value::Object(ord), account }));
        Ok(res(200, &Value::Object(s)))
    }

    async fn secrets_request(self: &Arc<Self>, plan: Vec<Value>, did: &str) -> R<HttpRes> {
        let labels: Vec<Value> = plan.iter().map(|p| p["label"].clone()).collect();
        let dev = self.device(did).unwrap_or(Value::Null);
        let mut info = Map::new();
        put_opt(&mut info, "device", get(&dev, "name"));
        info.insert("providers".into(), Value::Array(labels.clone()));
        if !(self.hooks.approve_secrets)(Value::Object(info)).await? {
            let mut st = self.st.lock().unwrap();
            self.note(&mut st, "keys-denied", Some(&dev), json!({"providers": labels}));
            return Ok(res(403, &json!({"error": l("ui.94818adecd91")})));
        }
        let mut results = Vec::new();
        for item in &plan {
            let provider = item["provider"].clone();
            match (self.hooks.secrets)(js_string(&provider), item["fields"].clone()).await {
                Ok(()) => results.push(json!({"provider": provider, "label": item["label"], "ok": true})),
                Err(e) => results.push(json!({"provider": provider, "label": item["label"], "ok": false, "error": slice16(&e, 200)})),
            }
        }
        let ok: Vec<Value> = results.iter().filter(|r| r["ok"] == json!(true)).map(|r| r["label"].clone()).collect();
        let failed: Vec<Value> = results.iter().filter(|r| r["ok"] != json!(true)).map(|r| r["label"].clone()).collect();
        {
            let mut st = self.st.lock().unwrap();
            let d = self.with_device(&mut st, did, |d| d.clone()).unwrap_or(dev);
            self.note(&mut st, "keys", Some(&d), json!({"ok": ok, "failed": failed}));
            let t = (self.now)();
            self.with_device(&mut st, did, |d| d["lastSync"] = num(t));
            self.persist_locked(&st)?;
        }
        (self.hooks.on_change)();
        Ok(res(200, &json!({"results": results})))
    }
}

// ====================================================================== owner-link

/// `joinOwner(sync, digits)` reads these from the LanSync object.
pub struct OwnerAdapter(pub Arc<LanSync>);
impl OwnerSync for OwnerAdapter {
    fn owner_joining(&self) -> bool {
        self.0.owner_joining.load(Ordering::SeqCst)
    }
    fn set_owner_joining(&self, v: bool) {
        self.0.owner_joining.store(v, Ordering::SeqCst)
    }
    fn start(&self) -> owner_link::BoxFut<'_, R<()>> {
        Box::pin(async move { self.0.start().await })
    }
    fn host(&self) -> String {
        self.0.host()
    }
    fn fingerprint(&self) -> Value {
        self.0.st.lock().unwrap().fingerprint.clone().map(Value::String).unwrap_or(Value::Null)
    }
    fn port(&self) -> Value {
        json!(self.0.st.lock().unwrap().port)
    }
    fn name(&self) -> Value {
        json!(self.0.name())
    }
    fn android_owns_connections(&self) -> bool {
        self.0.android_owns_connections()
    }
    fn device_secret(&self, id: &Value) -> Option<R<String>> {
        let d = devices(&self.0.st.lock().unwrap().saved).iter().find(|d| strict(get(d, "id"), Some(id))).cloned()?;
        Some(self.0.unseal(d.get("secret").unwrap_or(&Value::Null)))
    }
    fn same_model(&self, name: &Value) -> bool {
        self.0.same_model(Some(name))
    }
    fn bootstrap(&self, expected_install_id: Value) -> owner_link::BoxFut<'_, R<Value>> {
        Box::pin(async move { self.0.bootstrap(true, expected_install_id).await })
    }
}

// ====================================================================== app wiring

static TOSS_REQUEST: Mutex<Option<AsyncFn1<Value, Value>>> = Mutex::new(None);
static INSTANCE: OnceLock<Arc<LanSync>> = OnceLock::new();

/// What main.cjs / relay-client.cjs put on the LanSync object: `onRelay` = `app.pennyRelayHandshake` (relay_client::
/// auto_join), `onRelayInfo` = `app.pennyRelay.relayInfo()`, `onPcName` = `client.profileChanged()` (relay_client::
/// pc_name_changed, which also takes the LAN name that relay-client read from `app.pennyLanSync.name`).
pub fn app_relay_props() -> RelayProps {
    RelayProps {
        on_relay_info: Some(Arc::new(|| Box::pin(async { super::relay_client::relay_info() }))),
        on_relay: Some(Arc::new(|p: Value| Box::pin(async move { super::relay_client::auto_join(&p).await }))),
        on_pc_name: Some(Arc::new(|name: String| {
            tauri::async_runtime::spawn(async move {
                let _ = super::relay_client::pc_name_changed(Some(name)).await;
            });
        })),
    }
}

/// relay-client's calls into lan-sync (`relay_client::set_hook` ops): `name` = `app.pennyLanSync.name`, `lanKill` =
/// `app.pennyLanSync.kill()`. Returns None for other ops (the integrator chains this into the one relay hook).
pub async fn relay_hook_op(op: &str) -> Option<R<Value>> {
    let s = instance()?;
    match op {
        "name" => Some(Ok(json!(s.name()))),
        "lanKill" => Some(s.kill().await.map(|_| Value::Null)),
        _ => None,
    }
}
/// toss-backend (when ported) hands over `tossRequest(path)` for the phone's read-only Toss proxy.
pub fn set_toss_request(f: AsyncFn1<Value, Value>) {
    *TOSS_REQUEST.lock().unwrap() = Some(f);
}
/// The app's LanSync (relay-client and the tray read it, as `app.lanSync` / the register() return value).
pub fn instance() -> Option<Arc<LanSync>> {
    INSTANCE.get().cloned()
}
/// main.rs: `app.on('before-quit')` -> stop the server without changing `enabled`.
pub async fn before_quit() {
    if let Some(s) = instance() {
        let _ = s.stop(false).await;
    }
}

const BROWSER_JS: &str = "Object.fromEntries(Object.keys(localStorage).filter(k=>k.startsWith(\"desktop.\")||k.startsWith(\"openalgo\")||k.startsWith(\"oac-widget:\")||k.startsWith(\"penny.indicators.\")||k.startsWith(\"desk.\")||k.startsWith(\"flow.\")).map(k=>[k,localStorage.getItem(k)]))";

fn mobile_watch_js(watch: &Value) -> String {
    format!("(async()=>{{const items={},r=await tossDesk.getWatchlist();if(!r.ok)throw Error('Watch import failed');const watch=r.data;const tags=await import('./symbol-tags.mjs');for(const item of items){{if(!['upbit','binance','pc'].includes(item.provider))continue;if(!watch.items.some(w=>w.symbol===item.symbol)&&watch.items.length<500)watch.items.push({{symbol:item.symbol,name:item.name,label:item.symbol.slice(0,4),color:item.provider==='pc'?'red':'crypto',market:item.provider==='pc'?(/^[0-9]{{6}}$/.test(item.symbol)?'KR':'US'):'CRYPTO'}});for(const tag of item.tags)tags.addTag([item.symbol],tag);}}const saved=await tossDesk.saveWatchlist(watch);if(!saved.ok)throw Error('Watch save failed');try{{await window.desk?.reloadWatch?.();}}catch{{}}return true;}})()", stringify(watch))
}

/// `secretsScript(provider, fields)`
pub fn secrets_script(provider: &str, fields: &Value) -> String {
    t("ui.34353aff48dc", &[("p0", stringify(&json!(provider))), ("p1", stringify(fields))])
}

/// The page that runs renderer code for the PC (`window()` in the JS): the main window, not while locked.
fn page(ctx: &Ctx) -> R<u64> {
    if super::security::locked() {
        return Err(l("ui.b6340e4fe1fd"));
    }
    sc::main_window(ctx).ok_or_else(|| l("ui.b6340e4fe1fd"))
}

/// `confirmSecretsDialog(BrowserWindow, {device, providers})`: warning box "Save" / "Cancel" (default Cancel) on the
/// main window (restored, shown, focused, flashed). Returns true only for the first button.
pub async fn confirm_secrets_dialog(ctx: &Ctx, device: &str, providers: &[String]) -> bool {
    use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons, MessageDialogKind};
    let Some(app) = &ctx.app else { return false };
    use tauri::Manager as _;
    let parent = sc::main_window(ctx).and_then(|id| app.get_webview_window(&crate::wins::label(id)));
    if let Some(w) = &parent {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        let _ = w.request_user_attention(Some(tauri::UserAttentionType::Critical));
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut b = app
        .dialog()
        .message(format!("{}{}", providers.join("\n"), l("ui.04951632a98b")))
        .title(format!("{}{}", device, l("ui.99e34cb95e16")))
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(l("ui.0b1a760bc251"), l("ui.36fa75378799")));
    if let Some(w) = &parent {
        b = b.parent(w);
    }
    let _ = l("ui.d3c3ae22c9a7"); // Electron puts this in `title`; a Windows task dialog shows the message line as title
    b.show(move |ok| {
        let _ = tx.send(ok);
    });
    let r = rx.await.unwrap_or(false);
    if let Some(w) = &parent {
        let _ = w.request_user_attention(None);
    }
    r
}

fn app_hooks(ctx: &Arc<Ctx>) -> Hooks {
    let c1 = ctx.clone();
    let c2 = ctx.clone();
    let c3 = ctx.clone();
    let c4 = ctx.clone();
    let c5 = ctx.clone();
    Hooks {
        browser: Arc::new(move || {
            let c = c1.clone();
            Box::pin(async move { sc::execute_js(&c, page(&c)?, BROWSER_JS).await })
        }),
        market: Arc::new(move |method, args| {
            let c = c2.clone();
            Box::pin(async move {
                if method == "tossGet" {
                    if super::security::locked() {
                        return Err(l("ui.b6340e4fe1fd"));
                    }
                    let f = TOSS_REQUEST.lock().unwrap().clone();
                    // STAGE10-TODO(toss-backend): tossRequest lives in toss-backend.cjs (not in Rust yet)
                    let f = f.ok_or("Toss proxy unavailable")?;
                    let r = f(args.get("path").cloned().unwrap_or(Value::Null)).await?;
                    return Ok(json!({"result": r}));
                }
                let code = t("ui.660713e5640d", &[("p0", stringify(&json!(method))), ("p1", stringify(&args))]);
                sc::execute_js(&c, page(&c)?, &code).await
            })
        }),
        on_mobile: Arc::new(move |state| {
            let c = c3.clone();
            Box::pin(async move {
                // `app.pennyRelay.applyWatchAuthority` (relay_client is always present in the Rust host)
                if truthy(get(&state, "watchSync")) {
                    return super::relay_client::apply_watch_authority(&state["watchSync"]).await;
                }
                sc::execute_js(&c, page(&c)?, &mobile_watch_js(get(&state, "watch").unwrap_or(&Value::Null))).await.map(|_| ())
            })
        }),
        watch_outbox: Arc::new(|| {
            Box::pin(async move {
                super::relay_client::watch_outbox_now().await
            })
        }),
        access: Arc::new(|| !super::security::locked()),
        on_change: Arc::new(|| {}),
        approve_secrets: Arc::new(move |info| {
            let c = c4.clone();
            Box::pin(async move {
                let providers: Vec<String> = info["providers"].as_array().map(|a| a.iter().map(js_string).collect()).unwrap_or_default();
                Ok(confirm_secrets_dialog(&c, &str_of(get(&info, "device")), &providers).await)
            })
        }),
        secrets: Arc::new(move |provider, fields| {
            let c = c5.clone();
            Box::pin(async move { sc::execute_js(&c, page(&c)?, &secrets_script(&provider, &fields)).await.map(|_| ()) })
        }),
        network_addresses: Some(Arc::new(|| Box::pin(async { Ok(sc::private_network_addresses()) }))),
    }
}

fn envelope(r: R<Value>) -> Value {
    match r {
        Ok(v) => json!({"ok": true, "data": v}),
        Err(m) => json!({"ok": false, "error": {"message": m}}),
    }
}

/// The JS `p={}` default: undefined -> {}, null stays null.
fn arg_p(c: &crate::ipc::Call) -> Value {
    match c.args.first() {
        None => json!({}),
        Some(v) if crate::ipc::is_undef(v) => json!({}),
        Some(v) => crate::ipc::unwrap(v.clone()),
    }
}

async fn channel(ctx: Arc<Ctx>, win: u64, name: &'static str, p: Value, sync: Arc<LanSync>) -> R<Value> {
    if !sc::is_main_window(&ctx, win) {
        return Err("Main window only".into());
    }
    if ["pair", "stop", "revoke", "renameDevice"].contains(&name) {
        sync.assert_pc_connection_control()?;
    }
    match name {
        "unlink" => {
            sync.unlink().await?;
            let _ = super::relay_client::forget().await;
            Ok(json!({"ok": true}))
        }
        "kill" => {
            let wipe = super::relay_client::send_wipe().await;
            sync.kill().await?;
            let _ = super::relay_client::forget().await;
            Ok(json!({"wipe": wipe}))
        }
        "joinOwner" => {
            let code = prop(&p, "code")?.cloned().unwrap_or(Value::Null);
            owner_link::join_owner(&OwnerAdapter(sync.clone()), &code).await
        }
        "keysQr" => {
            if super::security::locked() {
                return Err(l("ui.b6340e4fe1fd"));
            }
            sync.keys_qr().await
        }
        "chartCache" => sync.chart_cache_get(&p),
        "status" => Ok(sync.status()),
        "pair" => sync.pairing(false).await,
        "stop" => sync.stop(true).await.map(|_| undef()),
        "revoke" => {
            let id = prop(&p, "id")?.map(js_string).unwrap_or_default();
            sync.revoke(&id, Some(&l("ui.09c6b61b7c82")), "revoke").map(|_| undef())
        }
        "history" => Ok(json!({"history": sync.history(200)})),
        "name" => {
            let n = sync.set_pc_name(prop(&p, "name")?)?;
            Ok(json!({"name": n}))
        }
        "renameDevice" => sync.rename_phone(prop(&p, "id")?, prop(&p, "name")?),
        _ => Err("unknown".into()),
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let opts = Opts {
        root: ctx.user_data.clone(),
        secure: sc::app_secure(ctx),
        hooks: app_hooks(ctx),
        name: None,
        now: Arc::new(super::sec_common::now_ms),
        host: "0.0.0.0".into(),
        port: PORT,
        expire_ms: EXPIRE_MS,
        max_phones: MAX_PHONES,
    };
    let sync = LanSync::new(opts);
    sync.set_relay_props(app_relay_props());
    let _ = INSTANCE.set(sync.clone());
    for name in ["unlink", "kill", "joinOwner", "keysQr", "chartCache", "status", "pair", "stop", "revoke", "history", "name", "renameDevice"] {
        let s = sync.clone();
        r.handle(&format!("lan-sync:{name}"), move |c| {
            let s = s.clone();
            async move {
                let p = arg_p(&c);
                Ok(crate::ipc::wrap(envelope(channel(c.ctx.clone(), c.win, name, p, s).await)))
            }
        });
    }
    r.handle("lan-sync:mobile", |c| async move {
        let data = if sc::is_main_window(&c.ctx, c.win) { read_json(&c.ctx.user_data.join("mobile-state.json")).unwrap_or(Value::Null) } else { Value::Null };
        Ok(crate::ipc::wrap(json!({"ok": true, "data": data})))
    });
    let (has, enabled) = {
        let st = sync.st.lock().unwrap();
        (!devices(&st.saved).is_empty(), st.saved.get("enabled") != Some(&json!(false)))
    };
    if has && enabled {
        let s = sync.clone();
        tauri::async_runtime::spawn(async move {
            let _ = s.start().await;
        });
    }
}

// ====================================================================== contract-test instances

/// `keyQrPayload` as the JS returns it (without the internal `json` field).
fn key_qr_payload_js(configs: &Map<String, Value>, pc: &str, now: f64) -> Value {
    let mut v = key_qr_payload(configs, pc, now);
    if let Value::Object(m) = &mut v {
        m.remove("json");
    }
    v
}

static TESTS: Mutex<Option<HashMap<String, (Arc<LanSync>, Arc<Mutex<TestLog>>)>>> = Mutex::new(None);
static TEST_NOW: Mutex<f64> = Mutex::new(0.0);

#[derive(Default)]
pub struct TestLog {
    calls: Vec<Value>,
    locked: bool,
    approve: bool,
}

/// Scripted hooks, identical to the JS ones in contract-s10-sync.cjs.
fn test_hooks(log: Arc<Mutex<TestLog>>, with_net: bool) -> Hooks {
    let push = {
        let log = log.clone();
        move |v: Value| log.lock().unwrap().calls.push(v)
    };
    let (p1, p2, p3, p4, p5, p6, p7) = (push.clone(), push.clone(), push.clone(), push.clone(), push.clone(), push.clone(), push.clone());
    let l2 = log.clone();
    let l3 = log.clone();
    Hooks {
        browser: Arc::new(move || {
            p1(json!(["browser"]));
            Box::pin(async { Ok(json!({"desktop.theme": "dark", "flow.x": "1"})) })
        }),
        market: Arc::new(move |method, args| {
            p2(json!(["market", method, args]));
            Box::pin(async move {
                match method.as_str() {
                    "journal" => Err("market down".into()),
                    "orderAccounts" => Ok(json!({"accounts": [
                        {"provider": "toss", "id": "A1", "label": "Toss 1", "ready": true, "demo": true, "limitKrw": 5000000},
                        {"provider": "kis", "id": "K1", "label": "KIS", "ready": true, "live": true},
                        {"provider": "kis", "id": "K2", "ready": true}]})),
                    "quotes" => Ok(json!({"data": [{"symbol": "005930", "lastPrice": 70000}, {"symbol": "AAPL", "price": 201.5}]})),
                    "chartCache" => Ok(json!({"bars": [], "source": "market"})),
                    _ => Ok(json!({"method": method, "args": args})),
                }
            })
        }),
        on_mobile: Arc::new(move |s| {
            p3(json!(["mobile", s]));
            Box::pin(async { Ok(()) })
        }),
        watch_outbox: Arc::new(move || {
            p4(json!(["outbox"]));
            Box::pin(async { Ok(json!({"kind": "watch", "v": 2, "from": "pc", "pc": "pc-test-0001", "ops": []})) })
        }),
        access: Arc::new(move || !l2.lock().unwrap().locked),
        on_change: Arc::new(move || p5(json!(["change"]))),
        approve_secrets: Arc::new(move |info| {
            p6(json!(["approve", info]));
            let ok = l3.lock().unwrap().approve;
            Box::pin(async move { Ok(ok) })
        }),
        secrets: Arc::new(move |provider, fields| {
            p7(json!(["secrets", provider, fields]));
            Box::pin(async move {
                if provider == "fmp" {
                    Err(format!("bad key {}", str_of(get(&fields, "apiKey"))))
                } else {
                    Ok(())
                }
            })
        }),
        network_addresses: if with_net { Some(Arc::new(|| Box::pin(async { Ok(vec!["127.0.0.1".to_string()]) }))) } else { None },
    }
}

fn test_get(id: &str) -> R<(Arc<LanSync>, Arc<Mutex<TestLog>>)> {
    TESTS.lock().unwrap().get_or_insert_with(HashMap::new).get(id).cloned().ok_or_else(|| "no instance".to_string())
}

/// `__test:sync` ops `lan.*` (see contract-s10-sync.cjs).
pub async fn test_op(op: &str, p: &Value) -> R<Value> {
    let id = p["id"].as_str().unwrap_or("a").to_string();
    Ok(match op {
        "setNow" => {
            *TEST_NOW.lock().unwrap() = p["now"].as_f64().unwrap_or(0.0);
            Value::Null
        }
        "new" => {
            let log = Arc::new(Mutex::new(TestLog { approve: true, ..Default::default() }));
            let opts = Opts {
                root: PathBuf::from(p["root"].as_str().unwrap_or(".")),
                secure: Arc::new(sc::FakeSecure),
                hooks: test_hooks(log.clone(), p["net"].as_bool().unwrap_or(false)),
                name: p["name"].as_str().map(str::to_string),
                now: Arc::new(|| *TEST_NOW.lock().unwrap()),
                host: p["host"].as_str().unwrap_or("127.0.0.1").to_string(),
                port: p["port"].as_u64().unwrap_or(0) as u16,
                expire_ms: p["expireMs"].as_f64().unwrap_or(EXPIRE_MS),
                max_phones: p["maxPhones"].as_u64().unwrap_or(2) as usize,
            };
            let s = LanSync::new(opts);
            if p["relay"].as_bool().unwrap_or(false) {
                let l2 = log.clone();
                let l3 = log.clone();
                let l4 = log.clone();
                s.set_relay_props(RelayProps {
                    on_relay_info: Some(Arc::new(move || {
                        l2.lock().unwrap().calls.push(json!(["relayInfo"]));
                        Box::pin(async { Ok(json!({"relay": "info"})) })
                    })),
                    on_relay: Some(Arc::new(move |v| {
                        l3.lock().unwrap().calls.push(json!(["relay", v]));
                        Box::pin(async move { Ok(json!({"relayed": v})) })
                    })),
                    on_pc_name: Some(Arc::new(move |n| l4.lock().unwrap().calls.push(json!(["pcName", n])))),
                });
            }
            TESTS.lock().unwrap().get_or_insert_with(HashMap::new).insert(id, (s, log));
            Value::Null
        }
        "set" => {
            let (_, log) = test_get(&id)?;
            let mut g = log.lock().unwrap();
            if let Some(b) = p["locked"].as_bool() {
                g.locked = b;
            }
            if let Some(b) = p["approve"].as_bool() {
                g.approve = b;
            }
            Value::Null
        }
        "calls" => {
            let (_, log) = test_get(&id)?;
            let c = std::mem::take(&mut log.lock().unwrap().calls);
            Value::Array(c)
        }
        "keyQrPayload" | "validateMobile" | "validateSecrets" | "allowed" | "signature" | "portableFile" => {
            let r: R<Value> = match op {
                "keyQrPayload" => Ok(key_qr_payload_js(p["configs"].as_object().unwrap_or(&Map::new()), p["pc"].as_str().unwrap_or(""), p["now"].as_f64().unwrap_or(0.0))),
                "validateMobile" => validate_mobile(p.get("v").unwrap_or(&Value::Null)),
                "validateSecrets" => validate_secrets(p.get("v").unwrap_or(&Value::Null)).map(Value::Array),
                "allowed" => Ok(json!(allowed(p["name"].as_str().unwrap_or("")))),
                "signature" => Ok(json!(signature(
                    p["secret"].as_str().unwrap_or(""),
                    p["method"].as_str().unwrap_or(""),
                    p["url"].as_str().unwrap_or(""),
                    p["time"].as_str().unwrap_or(""),
                    p["nonce"].as_str().unwrap_or(""),
                    p["body"].as_str().unwrap_or("")
                ))),
                "portableFile" => portable_file(p["name"].as_str().unwrap_or(""), p.get("value").unwrap_or(&Value::Null), &sc::FakeSecure),
                _ => unreachable!(),
            };
            match r {
                Ok(v) => json!({"ok": true, "value": v}),
                Err(m) => json!({"ok": false, "error": m}),
            }
        }
        _ => {
            let (s, _) = test_get(&id)?;
            let r: R<Value> = match op {
                "start" => s.start().await.map(|_| undef()),
                "stop" => s.stop(p["persist"].as_bool().unwrap_or(true)).await.map(|_| undef()),
                "status" => Ok(s.status()),
                "port" => Ok(json!(s.st.lock().unwrap().port)),
                "fingerprint" => Ok(s.st.lock().unwrap().fingerprint.clone().map(Value::String).unwrap_or(Value::Null)),
                "pairing" => s.pairing(p["byOwner"].as_bool().unwrap_or(false)).await,
                "bootstrap" => s.bootstrap(p["byOwner"].as_bool().unwrap_or(false), p.get("expectedInstallId").cloned().unwrap_or(Value::Null)).await,
                "keysQr" => s.keys_qr().await,
                "revoke" => s.revoke(p["device"].as_str().unwrap_or(""), p["by"].as_str(), p["kind"].as_str().unwrap_or("revoke")).map(|_| undef()),
                "kill" => s.kill().await.map(|_| undef()),
                "unlink" => s.unlink().await.map(|_| undef()),
                "expire" => {
                    s.expire().await;
                    Ok(undef())
                }
                "renamePhone" => s.rename_phone(p.get("device"), p.get("name")),
                "setPcName" => s.set_pc_name(p.get("name")).map(|_| undef()),
                "history" => Ok(json!({"history": s.history(200)})),
                "chartCache" => s.chart_cache_get(p.get("p").unwrap_or(&Value::Null)),
                "saved" => Ok(s.saved_json()),
                "joinOwner" => owner_link::join_owner(&OwnerAdapter(s.clone()), p.get("code").unwrap_or(&Value::Null)).await,
                _ => Err(format!("unknown op {op}")),
            };
            match r {
                Ok(v) => json!({"ok": true, "value": v}),
                Err(m) => json!({"ok": false, "error": m}),
            }
        }
    })
}

#[cfg(test)]
mod pack_tests {
    use super::*;
    use penny_core::history_store::{HistoryStore, MergeReq, ReadReq};
    struct NoSecrets;
    impl Secure for NoSecrets {
        fn available(&self) -> bool {
            true
        }
        fn encrypt(&self, _: &str) -> R<Vec<u8>> {
            Err("test".into())
        }
        fn decrypt(&self, _: &[u8]) -> R<String> {
            Err("test".into())
        }
    }
    #[test]
    fn the_phone_gets_month_files_of_a_packed_series() {
        let base = std::env::temp_dir().join(format!("penny-lan-pack-{}", random_uuid()));
        let (root, frozen, phone) = (base.join("pc"), base.join("frozen"), base.join("phone"));
        for d in [&root, &frozen, &phone] {
            std::fs::create_dir_all(d).unwrap();
        }
        let days: Vec<Value> = (0..24).map(|m| json!({"timestamp": format!("{}-{:02}-05T00:00:00.000-05:00", 2020 + m / 12, m % 12 + 1), "openPrice": "10", "highPrice": "12", "lowPrice": "9", "closePrice": format!("{}", 10.0 + m as f64 / 100.0), "volume": "5"})).collect();
        let store = |sub: &str| {
            let mut s = HistoryStore::new(&root.join(sub).join("chart-history-v1").to_string_lossy());
            s.packs = true;
            s
        };
        let (own, yahoo) = (store(""), store("broker-history/yahoo-daily-v1"));
        let add = |s: &HistoryStore, symbol: &str| s.merge(&MergeReq { symbol: symbol.into(), interval: "1d".into(), key_adjusted: true, adjust_check: false, skip_adjust_check: true }, &days).unwrap();
        add(&own, "AAPL");
        add(&yahoo, "AAPL");
        let sync = LanSync::new(Opts { root: root.clone(), secure: Arc::new(NoSecrets), hooks: Hooks::default(), name: Some("t".into()), now: Arc::new(|| 0.0), host: "127.0.0.1".into(), port: 0, expire_ms: 1000.0, max_phones: 1 });
        let (files, skipped) = sync.manifest(&frozen).unwrap();
        assert!(skipped.is_empty());
        let files: Vec<_> = files.iter().filter(|(v, _)| v["path"].as_str().unwrap().contains("chart-history-v1/")).collect();
        assert_eq!(files.len(), 50);
        for (v, from) in files {
            let (name, data) = (v["path"].as_str().unwrap(), std::fs::read(from).unwrap());
            assert!(allowed(name) && !name.ends_with(".bin") && v["size"] == data.len() && v["sha256"] == sha256_hex(&data).as_str());
            let to = phone.join(name);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::write(to, data).unwrap();
        }
        let read = |d: &Path| HistoryStore::new(&d.join("chart-history-v1").to_string_lossy()).read(&ReadReq { symbol: "AAPL".into(), interval: "1d".into(), adjusted: true, before: f64::INFINITY, limit: 50000.0 }).unwrap().to_value()["candles"].clone();
        for sub in ["", "broker-history/yahoo-daily-v1"] {
            let (a, b) = (phone.join(sub), root.join(sub));
            assert!(!std::fs::read_to_string(a.join("chart-history-v1/AAPL--1d--adjusted/index.json")).unwrap().contains("pack"));
            assert_eq!(read(&a), read(&b));
            assert_eq!(read(&a).as_array().unwrap().len(), 24);
        }
        // a pack counts as its months: a big store is still left to candle requests
        for i in 0..90 {
            add(&yahoo, &format!("T{i}"));
        }
        assert!(sync.small("chart-history-v1") && !sync.small("broker-history"));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
