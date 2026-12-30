//! Port of the API half of `toss-backend.cjs`: settings (`settings.json`, 2-space JSON, same key order), the client secret
//! under safeStorage (= DPAPI, `market_common::secure`, as alpaca-history), the OAuth token (cache + shared pending request),
//! `tossRequest` through the Toss rate-limit queue (`api_scheduler`), the audit log (`trading_audit.jsonl`), the mock
//! data generator (time-addressed price path, candles, snapshot, portfolio) and `importPreviousCredentials`
//! (tossdesk-trader profile: Chromium `Local State` key unwrapped with DPAPI from Rust instead of PowerShell, AES-256-GCM).
//!
//! Exact JS number behaviour of the mock path: `Math.exp` is V8's fdlibm `ieee754::exp` (ported below, `js_exp`) so the
//! generated prices print the same digits as the JS original; hashSymbol is FNV-1a over the UTF-16 first units.
//!
//! Test-only switches (contract tests): `PENNY_TOSS_TEST_SAFESTORAGE=fake` makes safeStorage a reversible fake
//! (`'FAKE'+text` bytes, identical to the fake the JS side gets), `=off` makes encryption unavailable. The clock is
//! `market_common::now_ms` (`PENNY_FIXED_NOW_MS`).
//!
//! Differences: a settings.json that parses to a non-object (array / string) is ignored here; JS spread its indexes
//! into the settings. Network failures are "fetch failed" for every cause, a timeout is the AbortSignal text.
#![allow(dead_code)]
use super::hub_common::{iso, num, parse_date, ApiErr, BoxFut};
use super::main_locale::{l, t};
use crate::jsutil::{js_num, js_string};
use futures_util::future::{FutureExt as _, Shared};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const API_BASE: &str = "https://openapi.tossinvest.com";
pub const WS_URL: &str = "wss://openapi-ws.tossinvest.com/ws/v1";

static DIR: OnceLock<PathBuf> = OnceLock::new();
/// userData of the host (set by toss_backend::register).
pub fn set_user_data(p: PathBuf) {
    let _ = DIR.set(p);
}
pub fn data_dir() -> PathBuf {
    let d = DIR.get().cloned().unwrap_or_else(crate::ipc::user_data_dir);
    let _ = std::fs::create_dir_all(&d);
    d
}
pub fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}
pub fn audit_path() -> PathBuf {
    data_dir().join("trading_audit.jsonl")
}
pub fn now() -> f64 {
    super::market_common::now_ms()
}

// ---------------------------------------------------------------- small JS helpers
pub fn truthy(v: Option<&Value>) -> bool {
    super::hub_common::truthy(v)
}
/// `x ?? y` is nullish
pub fn nullish(v: Option<&Value>) -> bool {
    super::hub_common::nullish(v)
}
/// Numbers as JS prints them in JSON (integral floats become integers), recursively.
pub fn js_norm(v: Value) -> Value {
    match v {
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() => num(f),
            _ => Value::Number(n),
        },
        Value::Array(a) => Value::Array(a.into_iter().map(js_norm).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, x)| (k, js_norm(x))).collect()),
        x => x,
    }
}
/// Like `ipc::unwrap` but `undefined` members keep their key (as the codec marker): `Object.hasOwn(patch, k)` is true for them.
pub fn unwrap_keep(v: Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.into_iter().map(unwrap_keep).collect()),
        Value::Object(mut o) => {
            if o.len() == 1 {
                if let Some(inner) = o.remove("$o") {
                    return match inner {
                        Value::Object(m) => Value::Object(m.into_iter().map(|(k, x)| (k, unwrap_keep(x))).collect()),
                        x => x,
                    };
                }
                if o.contains_key("$x") {
                    return crate::ipc::undef();
                }
            }
            Value::Object(o.into_iter().map(|(k, x)| (k, unwrap_keep(x))).collect())
        }
        x => js_norm(x),
    }
}
/// `Math.min` / `Math.max` with NaN propagation
pub fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}
pub fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}
/// `Number(v)` (undefined -> NaN)
pub fn to_num(v: Option<&Value>) -> f64 {
    super::hub_common::to_num(v)
}
/// JS object key order: array-index keys ("0".."4294967294", canonical) first, ascending; then the others in insertion order.
pub fn js_key_order(v: Value) -> Value {
    fn index(k: &str) -> Option<u32> {
        let n: u32 = k.parse().ok()?;
        (n != u32::MAX && n.to_string() == k).then_some(n)
    }
    match v {
        Value::Object(o) => {
            let mut idx: Vec<(u32, String, Value)> = vec![];
            let mut rest: Vec<(String, Value)> = vec![];
            for (k, x) in o {
                let x = js_key_order(x);
                match index(&k) {
                    Some(n) => idx.push((n, k, x)),
                    None => rest.push((k, x)),
                }
            }
            idx.sort_by_key(|x| x.0);
            Value::Object(idx.into_iter().map(|(_, k, x)| (k, x)).chain(rest).collect())
        }
        Value::Array(a) => Value::Array(a.into_iter().map(js_key_order).collect()),
        x => x,
    }
}
/// `JSON.stringify(v, null, 2)`
pub fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(&js_key_order(super::hub_common::strip_undef(v))).unwrap_or_default()
}
/// `JSON.stringify(v)`
pub fn compact(v: &Value) -> String {
    serde_json::to_string(&js_key_order(super::hub_common::strip_undef(v))).unwrap_or_default()
}
/// `Buffer.from(s, 'base64')`: lenient (url-safe letters too, stops at '=', ignores other characters).
pub fn lenient_b64(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}
fn b64(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}
/// application/x-www-form-urlencoded (URLSearchParams serializer)
pub fn form_enc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'*' | b'-' | b'.' | b'_' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => o.push(b as char),
            b' ' => o.push('+'),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

// ---------------------------------------------------------------- safeStorage
fn test_ss() -> Option<String> {
    std::env::var("PENNY_TOSS_TEST_SAFESTORAGE").ok().filter(|s| !s.is_empty())
}
pub fn encryption_available() -> bool {
    match test_ss().as_deref() {
        Some("off") => false,
        Some(_) => true,
        None => super::market_common::secure::available(),
    }
}
fn ss_encrypt(text: &str) -> Result<String, String> {
    match test_ss().as_deref() {
        Some("off") => Err("Encryption is not available".into()),
        Some(_) => Ok(b64(format!("FAKE{text}").as_bytes())),
        None => super::market_common::secure::encrypt(text),
    }
}
fn ss_decrypt(b64s: &str) -> String {
    match test_ss().as_deref() {
        Some(_) => {
            let s = String::from_utf8_lossy(&lenient_b64(b64s)).into_owned();
            s.strip_prefix("FAKE").map(str::to_string).unwrap_or_default()
        }
        None => super::market_common::secure::decrypt(b64s),
    }
}
/// `encryptSecret(text)`
pub fn encrypt_secret(text: &str) -> Result<String, ApiErr> {
    if text.is_empty() {
        return Ok(String::new());
    }
    if encryption_available() {
        if let Ok(s) = ss_encrypt(text) {
            return Ok(format!("enc:{s}"));
        }
    }
    Err(ApiErr::new(l("ui.9ec4c1850fa8")))
}
/// `decryptSecret(value)` ('' for anything it cannot read)
pub fn decrypt_secret(v: Option<&Value>) -> String {
    let Some(Value::String(s)) = v else { return String::new() };
    if let Some(rest) = s.strip_prefix("enc:") {
        if encryption_available() {
            return ss_decrypt(rest);
        }
    }
    if let Some(rest) = s.strip_prefix("b64:") {
        return String::from_utf8_lossy(&lenient_b64(rest)).into_owned();
    }
    String::new()
}

// ---------------------------------------------------------------- settings
pub fn default_settings() -> Map<String, Value> {
    match json!({
        "mockMode": true, "clientId": "", "accountSeq": "", "liveOrdersEnabled": false, "smoothRendering": true,
        "wickDisplay": "soft", "priceView": "body", "sessionMode": "all", "maxOrderAmountKrw": 1000000, "notifications": true,
        "alwaysOnTop": false, "theme": "dark", "accent": "cyan", "density": "compact", "chartLibraryVersion": "2.6.0",
        "defaultSymbol": "005930", "defaultInterval": "5m", "windowBounds": null
    }) {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}
pub fn read_json(file: &std::path::Path) -> Option<Value> {
    let text = std::fs::read_to_string(file).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str::<Value>(text).ok().map(js_norm)
}
/// What settings.json holds right now.
enum Stored {
    Good(Map<String, Value>),
    /// no file: a fresh profile
    Missing,
    /// read, but not a JSON object
    Bad,
    /// the file is there but could not be read (locked, disk error)
    Unreadable(String),
}
fn stored_settings() -> Stored {
    match std::fs::read(settings_path()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Stored::Missing,
        Err(e) => Stored::Unreadable(e.to_string()),
        Ok(b) => match penny_core::user_json::parse(&String::from_utf8_lossy(&b)).map(js_norm) {
            Ok(Value::Object(m)) => Stored::Good(m),
            _ => Stored::Bad,
        },
    }
}
/// The settings last read or written successfully. Background loops and OFF_TURN channels read settings.json while another
/// task saves it (Electron did both on one thread): a failed read answers these, never "no keys = mock mode".
static LAST_GOOD: Mutex<Option<Map<String, Value>>> = Mutex::new(None);
fn last_good() -> std::sync::MutexGuard<'static, Option<Map<String, Value>>> {
    LAST_GOOD.lock().unwrap_or_else(|e| e.into_inner())
}
/// The stored settings, and whether there is a file that cannot be used (and no earlier good value to answer instead).
fn load_settings() -> (Map<String, Value>, bool) {
    // a file that stayed unusable is not waited for again on every call
    static GAVE_UP: AtomicBool = AtomicBool::new(false);
    let tries = if GAVE_UP.load(Ordering::Relaxed) { 1 } else { 4 };
    for attempt in 0..tries {
        match stored_settings() {
            Stored::Good(m) => {
                *last_good() = Some(m.clone());
                GAVE_UP.store(false, Ordering::Relaxed);
                return (m, false);
            }
            Stored::Missing => {
                *last_good() = None;
                return (Map::new(), false);
            }
            Stored::Bad | Stored::Unreadable(_) => {
                if let Some(m) = last_good().clone() {
                    return (m, false);
                }
                // another program may be writing it
                if attempt + 1 < tries {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }
    }
    if !GAVE_UP.swap(true, Ordering::Relaxed) {
        crate::host::log("settings.json cannot be used: no keys until it is saved again (a copy is kept as .bad)");
        penny_core::user_json::keep_bad(&settings_path());
    }
    (Map::new(), true)
}
/// `rawSettings()`. Difference from the JS: a settings file that exists but cannot be used is not mock mode. The last good
/// values are used; without any, the settings have no keys and `mockMode` false, so requests fail with "no keys" instead of
/// showing invented prices.
pub fn raw_settings() -> Map<String, Value> {
    let mut s = default_settings();
    let (stored, broken) = load_settings();
    for (k, v) in stored {
        s.insert(k, v);
    }
    if broken {
        s.insert("mockMode".into(), json!(false));
        return s;
    }
    if !truthy(s.get("clientId")) || decrypt_secret(s.get("clientSecretEncrypted").filter(|v| truthy(Some(v)))).is_empty() {
        s.insert("mockMode".into(), json!(true));
    }
    s
}
pub fn mock_mode() -> bool {
    truthy(raw_settings().get("mockMode"))
}
/// `!!rawSettings().clientSecretEncrypted`
pub fn secret_stored() -> bool {
    truthy(raw_settings().get("clientSecretEncrypted"))
}
/// `publicSettings()`
pub fn public_settings() -> Map<String, Value> {
    let mut s = raw_settings();
    let secret = decrypt_secret(s.get("clientSecretEncrypted").filter(|v| truthy(Some(v))));
    s.shift_remove("clientSecretEncrypted");
    s.insert("hasClientSecret".into(), json!(!secret.is_empty()));
    s.insert("encryptionAvailable".into(), json!(encryption_available()));
    s
}

type Hook = Arc<dyn Fn(bool) + Send + Sync>;
static THROTTLE_HOOK: OnceLock<Hook> = OnceLock::new();
/// toss_backend installs what `setBackgroundThrottling` does for every stream window.
pub fn set_throttle_hook(f: Hook) {
    let _ = THROTTLE_HOOK.set(f);
}

/// `writeSettings(patch)`; `patch` may hold `undefined` markers (own keys whose value is undefined).
/// One read-change-write at a time; the file is replaced in one step (never seen half written).
pub fn write_settings(patch: &Map<String, Value>) -> Result<Map<String, Value>, ApiErr> {
    static SAVING: Mutex<()> = Mutex::new(());
    let saving = SAVING.lock().unwrap_or_else(|e| e.into_inner());
    match stored_settings() {
        // keys and settings that cannot be read now must not be replaced by defaults
        Stored::Unreadable(e) if last_good().is_none() => return Err(ApiErr::new(e)),
        Stored::Bad => {
            penny_core::user_json::keep_bad(&settings_path());
        }
        _ => {}
    }
    let mut next = raw_settings();
    for (k, v) in patch {
        next.insert(k.clone(), v.clone());
    }
    if patch.contains_key("clientSecret") {
        if truthy(patch.get("clientSecret")) {
            let enc = encrypt_secret(&js_string(&patch["clientSecret"]))?;
            next.insert("clientSecretEncrypted".into(), json!(enc));
        } else if truthy(patch.get("clearSecret")) {
            next.shift_remove("clientSecretEncrypted");
        }
        next.shift_remove("clientSecret");
        next.shift_remove("clearSecret");
    }
    replace_settings(&pretty(&Value::Object(next))).map_err(|e| ApiErr::new(e.to_string()))?;
    drop(saving);
    if patch.contains_key("smoothRendering") {
        if let Some(h) = THROTTLE_HOOK.get() {
            h(!truthy(patch.get("smoothRendering")));
        }
    }
    if ["clientId", "clientSecret", "clearSecret"].iter().any(|k| patch.contains_key(*k)) {
        reset_token();
        *PENDING.lock().unwrap() = None;
    }
    Ok(public_settings())
}

/// Temp file + rename (retried: a virus scanner or another reader can hold the old file for a moment).
fn replace_settings(text: &str) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match super::hub_common::write_atomic(&settings_path(), text, true) {
            Err(_) if tries < 5 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            r => return r,
        }
    }
}

// ---------------------------------------------------------------- audit
fn redact(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .filter(|(_, x)| !crate::ipc::is_undef(x))
                .map(|(k, x)| {
                    let lk = k.to_lowercase();
                    let hit = ["secret", "token", "authorization"].iter().any(|w| lk.contains(w));
                    (k.clone(), if hit { json!("[REDACTED]") } else { redact(x) })
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(redact).collect()),
        x => x.clone(),
    }
}
/// `audit(event, detail)`: one JSON line in trading_audit.jsonl, secrets redacted.
pub fn audit(event: &str, detail: &Value) {
    let mut row = Map::new();
    row.insert("at".into(), json!(iso(now())));
    row.insert("event".into(), json!(event));
    if let Value::Object(o) = redact(detail) {
        for (k, v) in o {
            row.insert(k, v);
        }
    }
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(audit_path()) {
        let _ = f.write_all((compact(&Value::Object(row)) + "\n").as_bytes());
    }
}

// ---------------------------------------------------------------- token / request
#[derive(Default)]
struct TokenCache {
    token: Option<String>,
    expires_at: f64,
    key: String,
}
static TOKEN: Mutex<Option<TokenCache>> = Mutex::new(None);
type TokenFut = Shared<BoxFut<Result<String, ApiErr>>>;
static PENDING: Mutex<Option<(String, u64, TokenFut)>> = Mutex::new(None);
static PENDING_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static IP_BLOCKED: Mutex<f64> = Mutex::new(0.0);

pub fn reset_token() {
    *TOKEN.lock().unwrap() = None;
}
/// `tossIpBlockedAt`
pub fn ip_blocked_at() -> f64 {
    *IP_BLOCKED.lock().unwrap()
}
fn set_ip_blocked(v: f64) {
    *IP_BLOCKED.lock().unwrap() = v;
}
fn cached_token() -> Option<String> {
    TOKEN.lock().unwrap().as_ref().and_then(|c| c.token.clone())
}

/// 4.0.11 (user): Toss keeps one token per key, so a token issued on another device (the phone) knocks this one out. A 401 on
/// a token that is not near its expiry means exactly that: the PC yields (no reissue, realtime stops, requests are refused
/// here) until the user works in the app again (`reclaim`, sent by the renderer on real mouse / key input). Before, the PC
/// reissued at once, the phone did the same, and the two took the token from each other (Android 2.8.63 notes: 401 both ways).
static YIELDED: Mutex<f64> = Mutex::new(0.0);
pub fn yielded_at() -> f64 {
    *YIELDED.lock().unwrap()
}
/// A 401 came back for `token` (None = the cached one). Drops the cached token when it is that one; returns true when it was
/// still live (= another device took it) and the PC now yields.
pub fn note_unauthorized(token: Option<&str>) -> bool {
    let live = {
        let mut g = TOKEN.lock().unwrap();
        let same = g.as_ref().is_some_and(|c| token.is_none_or(|t| c.token.as_deref() == Some(t)));
        if !same {
            return false; // a newer token is in the cache already
        }
        let live = g.as_ref().is_some_and(|c| c.token.is_some() && now() < c.expires_at - 60000.0);
        *g = None;
        live
    };
    if live {
        let first = {
            let mut y = YIELDED.lock().unwrap();
            let f = *y == 0.0;
            if f {
                *y = now();
            }
            f
        };
        if first {
            super::toss_stream::yield_to_other_device();
        }
    }
    live
}
/// The user is working on this PC again: take the token back on the next request. True when the PC had yielded.
pub fn reclaim() -> bool {
    let mut y = YIELDED.lock().unwrap();
    let was = *y != 0.0;
    *y = 0.0;
    was
}
/// Test runs only (`__test:toss-issue-elsewhere`): ask Toss for a new token with the saved key and throw it away, as the
/// phone does when it connects. The token this app holds stops working; nothing is cached or logged here.
pub async fn issue_token_elsewhere() -> Result<(), ApiErr> {
    let s = raw_settings();
    let cid = s.get("clientId").filter(|v| truthy(Some(v))).map(js_string).unwrap_or_default();
    let secret = decrypt_secret(s.get("clientSecretEncrypted").filter(|v| truthy(Some(v))));
    if cid.is_empty() || secret.is_empty() {
        return Err(ApiErr::new(l("ui.6b7c9dce2a73")));
    }
    let body = format!("grant_type=client_credentials&client_id={}&client_secret={}", form_enc(&cid), form_enc(&secret));
    let req = penny_core::http::Request::post(format!("{API_BASE}/oauth2/token"), body.into_bytes()).header("Content-Type", "application/x-www-form-urlencoded").timeout(10000);
    let (status, ok, json) = scheduled("/oauth2/token", req, 0.0).await?;
    if !ok || json.get("access_token").filter(|v| truthy(Some(v))).is_none() {
        return Err(ApiErr::status(format!("token {status}"), status as f64));
    }
    Ok(())
}
fn yielded_err(status: f64) -> ApiErr {
    ApiErr { message: l("toss.yielded"), status, token_replaced: true, ..Default::default() }
}

pub fn scheduler() -> Arc<super::api_scheduler::ApiScheduler> {
    static S: OnceLock<Arc<super::api_scheduler::ApiScheduler>> = OnceLock::new();
    S.get_or_init(|| Arc::new(super::api_scheduler::ApiScheduler::default())).clone()
}

fn net_err(e: &impl std::fmt::Display) -> String {
    let m = format!("{e:#}").to_lowercase();
    if m.contains("timed out") || m.contains("timeout") {
        "The operation was aborted due to timeout".into()
    } else if m.starts_with("replay:") {
        e.to_string()
    } else {
        "fetch failed".into()
    }
}

/// fetch through the Toss queue; returns (status, ok, json or {} when the body is not JSON)
async fn scheduled(api_path: &str, req: penny_core::http::Request, priority: f64) -> Result<(u16, bool, Value), ApiErr> {
    let method = req.method.clone();
    let op: super::api_scheduler::Op = Arc::new(move || {
        let req = req.clone();
        Box::pin(async move { penny_core::http::send(req).await.map_err(|e| ApiErr::new(net_err(&e))) })
    });
    let res = scheduler().run(api_path, &method, op, priority).await?;
    let json = serde_json::from_slice::<Value>(&res.body).map(js_norm).unwrap_or_else(|_| json!({}));
    Ok((res.status, res.ok(), json))
}

fn sha256_hex(s: &str) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// `getToken(credentials)`; `credentials` = `{clientId, clientSecret}` or None.
pub async fn get_token(credentials: Option<&Value>) -> Result<String, ApiErr> {
    let s = raw_settings();
    let cid = credentials.and_then(|c| c.get("clientId")).filter(|v| !nullish(Some(v))).or(s.get("clientId")).cloned().unwrap_or(Value::Null);
    let secret = match credentials.and_then(|c| c.get("clientSecret")).filter(|v| !nullish(Some(v))) {
        Some(v) => v.clone(),
        None => json!(decrypt_secret(s.get("clientSecretEncrypted").filter(|v| truthy(Some(v))))),
    };
    if !truthy(Some(&cid)) || !truthy(Some(&secret)) {
        return Err(ApiErr::new(l("ui.6b7c9dce2a73")));
    }
    let (client_id, client_secret) = (js_string(&cid), js_string(&secret));
    let key = format!("{client_id}:{}", sha256_hex(&client_secret));
    if let Some(c) = TOKEN.lock().unwrap().as_ref() {
        if c.token.is_some() && c.key == key && now() < c.expires_at - 60000.0 {
            return Ok(c.token.clone().unwrap());
        }
    }
    let shared = {
        let p = PENDING.lock().unwrap();
        if let Some((k, _, f)) = p.as_ref() {
            if *k == key {
                Some(f.clone())
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(f) = shared {
        return f.await;
    }
    let k2 = key.clone();
    let fut: BoxFut<Result<String, ApiErr>> = Box::pin(async move {
        let body = format!("grant_type=client_credentials&client_id={}&client_secret={}", form_enc(&client_id), form_enc(&client_secret));
        let req = penny_core::http::Request::post(format!("{API_BASE}/oauth2/token"), body.into_bytes()).header("Content-Type", "application/x-www-form-urlencoded").timeout(10000);
        let (status, ok, json) = scheduled("/oauth2/token", req, 0.0).await?;
        let desc = json.get("error_description").filter(|v| truthy(Some(v))).map(js_string).unwrap_or_default();
        set_ip_blocked(if !ok && desc.to_lowercase().contains("ip address not allowed") { now() } else { 0.0 });
        let token = json.get("access_token").filter(|v| truthy(Some(v)));
        if !ok || token.is_none() {
            let msg = json.get("error_description").filter(|v| truthy(Some(v))).or(json.get("error").filter(|v| truthy(Some(v)))).map(js_string).unwrap_or_else(|| t("ui.f78762c6fae6", &[("p0", status.to_string())]));
            return Err(ApiErr { message: msg, status: status as f64, payload: json.clone(), ..Default::default() });
        }
        let token = js_string(token.unwrap());
        let e = json.get("expires_in").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(3600));
        let expires = to_num(Some(&e));
        *TOKEN.lock().unwrap() = Some(TokenCache { token: Some(token.clone()), expires_at: now() + expires * 1000.0, key: k2 });
        Ok(token)
    });
    let shared = fut.shared();
    let id = PENDING_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    *PENDING.lock().unwrap() = Some((key, id, shared.clone()));
    let r = shared.await;
    let mut p = PENDING.lock().unwrap();
    if p.as_ref().is_some_and(|(_, i, _)| *i == id) {
        *p = None;
    }
    r
}

/// `unwrap(json)`: `{result}` or `{data}` (without error) envelopes
pub fn unwrap_envelope(json: Value) -> Value {
    match json {
        Value::Object(mut o) => {
            if o.contains_key("result") {
                return o.shift_remove("result").unwrap();
            }
            if o.contains_key("data") && !truthy(o.get("error")) {
                return o.shift_remove("data").unwrap();
            }
            Value::Object(o)
        }
        x => x,
    }
}

/// The request URL: `new URL(apiPath, API_BASE)` + `searchParams.set` for every non-empty query value.
pub fn request_url(api_path: &str, query: Option<&Value>) -> String {
    let mut url = format!("{API_BASE}{api_path}");
    let mut pairs: Vec<String> = vec![];
    if let Some(Value::Object(q)) = query {
        for (k, v) in q {
            if v.is_null() || crate::ipc::is_undef(v) || v.as_str() == Some("") {
                continue;
            }
            let val = match v {
                Value::Number(n) => n.as_i64().map(|i| i.to_string()).unwrap_or_else(|| js_num(n.as_f64().unwrap_or(f64::NAN))),
                x => js_string(x),
            };
            let pair = format!("{}={}", form_enc(k), form_enc(&val));
            // URLSearchParams.set replaces an existing name in place
            match pairs.iter().position(|p| p.split('=').next() == Some(&form_enc(k))) {
                Some(i) => pairs[i] = pair,
                None => pairs.push(pair),
            }
        }
    }
    if !pairs.is_empty() {
        url.push('?');
        url.push_str(&pairs.join("&"));
    }
    url
}

/// 3.3.40: real orders are switched off. `toss_backend::order_service` and `toss_request` both read this.
pub const ORDERS_OFF: bool = true;
/// The request `options` describe is a GET (the default when no method is given).
pub fn is_get(options: &Value) -> bool {
    options.get("method").filter(|v| truthy(Some(v))).is_none_or(|m| js_string(m).eq_ignore_ascii_case("GET"))
}

/// `tossRequest(apiPath, options)`: options is the JS object (`query`, `method`, `body`, `account`, `accountSeq`,
/// `background`, `credentials`, `forceLive`, `retriedAuth`). Query values that are NaN are passed as the text "NaN"
/// (put `f64::NAN` through `hub_common::num` = null would drop it, so callers pass `json!("NaN")`).
///
/// While `ORDERS_OFF` is set every request but GET is refused here, before the token and the network: placing, changing and
/// cancelling orders are the only other requests this API has for the app, so no caller can go around the switch.
pub fn toss_request(api_path: String, options: Value) -> BoxFut<Result<Value, ApiErr>> {
    Box::pin(async move {
        if ORDERS_OFF && !is_get(&options) {
            return Err(ApiErr::new("ORDERS_OFF"));
        }
        let s = raw_settings();
        if truthy(s.get("mockMode")) && !truthy(options.get("forceLive")) {
            return Err(ApiErr::status("MOCK_MODE", 299.0));
        }
        let creds = options.get("credentials").filter(|c| truthy(Some(c)));
        if creds.is_none() && yielded_at() > 0.0 {
            return Err(yielded_err(409.0));
        }
        let token = get_token(creds).await?;
        let url = request_url(&api_path, options.get("query"));
        let method = options.get("method").filter(|v| truthy(Some(v))).map(js_string).unwrap_or_else(|| "GET".into());
        let mut req = penny_core::http::Request { method: method.clone(), url, timeout_ms: 10000, ..Default::default() };
        req.headers.push(("Authorization".into(), format!("Bearer {token}")));
        req.headers.push(("Accept".into(), "application/json".into()));
        let account_seq = match options.get("accountSeq") {
            Some(v) if !nullish(Some(v)) => v.clone(),
            _ => s.get("accountSeq").cloned().unwrap_or(Value::Null),
        };
        if truthy(options.get("account")) && !account_seq.is_null() && !crate::ipc::is_undef(&account_seq) && account_seq.as_str() != Some("") {
            req.headers.push(("X-Tossinvest-Account".into(), js_string(&account_seq)));
        }
        if let Some(b) = options.get("body").filter(|b| !crate::ipc::is_undef(b)) {
            req.headers.push(("Content-Type".into(), "application/json".into()));
            req.body = Some(compact(b).into_bytes());
        }
        let priority = if truthy(options.get("background")) { -10.0 } else { 0.0 };
        let (status, ok, json) = scheduled(&api_path, req, priority).await?;
        if status == 401 && !truthy(options.get("retriedAuth")) && creds.is_none() {
            if note_unauthorized(Some(&token)) {
                return Err(yielded_err(401.0));
            }
            let mut o = options.as_object().cloned().unwrap_or_default();
            o.insert("retriedAuth".into(), json!(true));
            return toss_request(api_path, Value::Object(o)).await;
        }
        let jerr = json.get("error").filter(|v| truthy(Some(v)));
        if !ok || jerr.is_some() {
            let msg = jerr
                .and_then(|e| e.get("message"))
                .filter(|v| truthy(Some(v)))
                .or(json.get("message").filter(|v| truthy(Some(v))))
                .map(js_string)
                .unwrap_or_else(|| t("ui.89e58cdbff3a", &[("p0", status.to_string())]));
            let desc = json.get("error_description").filter(|v| truthy(Some(v))).map(js_string).unwrap_or_default();
            if format!("{msg} {desc}").to_lowercase().contains("ip address not allowed") {
                set_ip_blocked(now());
            }
            return Err(ApiErr { message: msg, status: status as f64, payload: json.clone(), token_replaced: status == 401 && truthy(options.get("retriedAuth")), ..Default::default() });
        }
        set_ip_blocked(0.0);
        Ok(unwrap_envelope(json))
    })
}

/// `saveAndVerifyCredentials(credentials)` (module export used by the setup wizard / broker backend)
pub async fn save_and_verify_credentials(credentials: &Value) -> Result<Value, ApiErr> {
    get_token(Some(credentials)).await?;
    let mut p = Map::new();
    p.insert("clientId".into(), credentials.get("clientId").cloned().unwrap_or_else(crate::ipc::undef));
    p.insert("clientSecret".into(), credentials.get("clientSecret").cloned().unwrap_or_else(crate::ipc::undef));
    p.insert("mockMode".into(), json!(false));
    write_settings(&p)?;
    Ok(json!({"authenticated": true}))
}

// ---------------------------------------------------------------- mock data
/// V8 `Math.exp` (fdlibm e_exp.c as in v8/src/base/ieee754.cc)
pub fn js_exp(x: f64) -> f64 {
    const HALF: [f64; 2] = [0.5, -0.5];
    const O_THRESHOLD: f64 = 7.09782712893383973096e+02;
    const U_THRESHOLD: f64 = -7.45133219101941108420e+02;
    const LN2HI: [f64; 2] = [6.93147180369123816490e-01, -6.93147180369123816490e-01];
    const LN2LO: [f64; 2] = [1.90821492927058770002e-10, -1.90821492927058770002e-10];
    const INVLN2: f64 = 1.44269504088896338700e+00;
    const P1: f64 = 1.66666666666666019037e-01;
    const P2: f64 = -2.77777777770155933842e-03;
    const P3: f64 = 6.61375632143793436117e-05;
    const P4: f64 = -1.65339022054652515390e-06;
    const P5: f64 = 4.13813679705723846039e-08;
    const E: f64 = std::f64::consts::E;
    const TWOM1000: f64 = 9.33263618503218878990e-302;
    const TWO1023: f64 = 8.988465674311579539e307;
    let bits = x.to_bits();
    let mut hx = (bits >> 32) as u32;
    let xsb = ((hx >> 31) & 1) as usize;
    hx &= 0x7FFF_FFFF;
    let (mut hi, mut lo, mut k): (f64, f64, i32) = (0.0, 0.0, 0);
    let mut x = x;
    if hx >= 0x4086_2E42 {
        if hx >= 0x7FF0_0000 {
            let lx = bits as u32;
            if ((hx & 0xFFFFF) | lx) != 0 {
                return x + x;
            }
            return if xsb == 0 { x } else { 0.0 };
        }
        if x > O_THRESHOLD {
            return f64::INFINITY;
        }
        if x < U_THRESHOLD {
            return 0.0;
        }
    }
    if hx > 0x3FD6_2E42 {
        if hx < 0x3FF0_A2B2 {
            if x == 1.0 {
                return E;
            }
            hi = x - LN2HI[xsb];
            lo = LN2LO[xsb];
            k = 1 - xsb as i32 - xsb as i32;
        } else {
            k = (INVLN2 * x + HALF[xsb]) as i32;
            let t = k as f64;
            hi = x - t * LN2HI[0];
            lo = t * LN2LO[0];
        }
        x = hi - lo;
    } else if hx < 0x3E30_0000 {
        if 1.0e300 + x > 1.0 {
            return 1.0 + x;
        }
    } else {
        k = 0;
    }
    let t = x * x;
    let twopk = if k >= -1021 { f64::from_bits(((0x3FF0_0000i64 + ((k as i64) << 20)) as u64) << 32) } else { f64::from_bits(((0x3FF0_0000i64 + (((k + 1000) as i64) << 20)) as u64) << 32) };
    let c = x - t * (P1 + t * (P2 + t * (P3 + t * (P4 + t * P5))));
    if k == 0 {
        return 1.0 - ((x * c) / (c - 2.0) - x);
    }
    let y = 1.0 - ((lo - (x * c) / (2.0 - c)) - hi);
    if k >= -1021 {
        if k == 1024 {
            return y * 2.0 * TWO1023;
        }
        y * twopk
    } else {
        y * twopk * TWOM1000
    }
}

/// `isKrSymbol` (/^\d[0-9A-Z]{5}$/i on the trimmed text)
pub fn is_kr_symbol(s: &str) -> bool {
    let b = s.trim().as_bytes();
    b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_alphanumeric())
}
pub fn market_of(s: &str) -> &'static str {
    if is_kr_symbol(s) {
        "kr"
    } else {
        "us"
    }
}
fn cur(s: &str) -> &'static str {
    if is_kr_symbol(s) {
        "KRW"
    } else {
        "USD"
    }
}
/// `hashSymbol` (FNV-1a over the first UTF-16 unit of each code point)
pub fn hash_symbol(s: &str) -> u32 {
    let mut h: u32 = 2166136261;
    let mut buf = [0u16; 2];
    for ch in s.chars() {
        let u = ch.encode_utf16(&mut buf)[0];
        h ^= u as u32;
        h = h.wrapping_mul(16777619);
    }
    h
}
pub fn mock_base(symbol: &str) -> f64 {
    let h = hash_symbol(symbol) as f64;
    if is_kr_symbol(symbol) {
        20000.0 + (h % 150000.0)
    } else {
        20.0 + (h % 50000.0) / 100.0
    }
}
pub fn mock_price_at(symbol: &str, time_ms: f64) -> f64 {
    let t = time_ms / 1000.0;
    let seed = hash_symbol(symbol);
    const SCALES: [(f64, f64); 9] = [(15.0, 0.00018), (90.0, 0.00045), (420.0, 0.0012), (1800.0, 0.0025), (7200.0, 0.0045), (86400.0, 0.018), (604800.0, 0.045), (2592000.0, 0.09), (31536000.0, 0.16)];
    let mut log_return = 0.0;
    for (j, (period, amplitude)) in SCALES.iter().enumerate() {
        let index = (t / period).floor();
        let fraction = t / period - index;
        let random = |i: f64| hash_symbol(&format!("{seed}:{j}:{}", js_num(i))) as f64 / 4294967295.0 * 2.0 - 1.0;
        log_return += amplitude * (random(index) * (1.0 - fraction) + random(index + 1.0) * fraction);
    }
    mock_base(symbol) * js_exp(log_return)
}
fn utc_parts(ms: f64) -> (i64, i64, i64, i64) {
    let days = (ms / 86400000.0).floor() as i64;
    let (y, m, d) = super::hub_common::civil_from_days(days);
    let wd = (days + 4).rem_euclid(7); // 1970-01-01 was a Thursday
    (y, m, d, wd)
}
fn date_utc(y: i64, m0: i64, d: i64) -> f64 {
    // Date.UTC(y, m0, d) with month / day overflow
    let total = y * 12 + m0;
    let (yy, mm) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    (super::hub_common::days_from_civil(yy, mm, 1) + d - 1) as f64 * 86400000.0
}
fn step_of(interval: &str) -> f64 {
    match interval {
        "1m" => 60.0,
        "3m" => 180.0,
        "5m" => 300.0,
        "15m" => 900.0,
        "30m" => 1800.0,
        "1h" => 3600.0,
        "2h" => 7200.0,
        "4h" => 14400.0,
        "1d" => 86400.0,
        _ => 60.0,
    }
}
pub fn mock_bucket(time: f64, interval: &str) -> f64 {
    if time.is_nan() {
        return f64::NAN;
    }
    if interval == "1M" || interval == "1W" {
        let (y, m, d, wd) = utc_parts((time * 1000.0).trunc());
        if interval == "1M" {
            return date_utc(y, m - 1, 1) / 1000.0;
        }
        return date_utc(y, m - 1, d - (wd + 6) % 7) / 1000.0;
    }
    let s = step_of(interval);
    (time / s).floor() * s
}
pub fn mock_next_bucket(time: f64, interval: &str) -> f64 {
    if interval == "1M" {
        let (y, m, _, _) = utc_parts((time * 1000.0).trunc());
        return date_utc(y, m, 1) / 1000.0;
    }
    time + if interval == "1W" { 604800.0 } else { step_of(interval) }
}
fn iso_checked(ms: f64) -> Result<String, ApiErr> {
    super::hub_common::iso_opt(ms.trunc()).ok_or_else(|| ApiErr::new("Invalid time value"))
}
/// `generateMockCandles(symbol, interval, count, before)`
pub fn generate_mock_candles(symbol: &str, interval: &str, count: f64, before: Option<&Value>) -> Result<Value, ApiErr> {
    let now_s = now() / 1000.0;
    let start = match before.filter(|b| truthy(Some(b))) {
        Some(b) => {
            let p = match b {
                Value::String(s) => parse_date(s),
                x => parse_date(&js_string(x)),
            };
            p / 1000.0
        }
        None => now_s,
    };
    let mut time = mock_bucket(start, interval);
    let mut candles = vec![];
    let kr = is_kr_symbol(symbol);
    let mut i = 0.0;
    while i < count {
        let end = js_min(mock_next_bucket(time, interval), now_s);
        let open = mock_price_at(symbol, time * 1000.0);
        let close = mock_price_at(symbol, end * 1000.0);
        let (mut high, mut low) = (open.max(close), open.min(close));
        let sample_step = if end - time <= 14400.0 { 60.0 } else { 3600.0 };
        let mut sample = time;
        while sample < end {
            let v = mock_price_at(symbol, sample * 1000.0);
            high = high.max(v);
            low = low.min(v);
            sample += sample_step;
        }
        let tstr = js_num(time);
        let wick = open * 0.00012 * (0.2 + hash_symbol(&format!("{symbol}:wick:{tstr}")) as f64 / 4294967295.0) * (0f64.max(end - time) / 60.0).sqrt();
        let vol_raw = (if kr { 2400.0 } else { 700.0 }) * 0f64.max(end - time) / 60.0 * (0.3 + hash_symbol(&format!("{symbol}:volume:{tstr}")) as f64 / 4294967295.0 * 1.7);
        let volume = js_round(vol_raw);
        candles.push(json!({"timestamp": iso_checked(time * 1000.0)?, "openPrice": js_num(open), "highPrice": js_num(high + wick), "lowPrice": js_num(low - wick), "closePrice": js_num(close), "volume": js_num(volume), "currency": cur(symbol)}));
        time = mock_bucket(time - 1.0, interval);
        i += 1.0;
    }
    Ok(json!({"candles": candles, "nextBefore": iso_checked(time * 1000.0)?}))
}
/// `Math.round`
pub fn js_round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let f = x.floor();
    if x - f >= 0.5 {
        f + 1.0
    } else {
        f
    }
}
/// `mockSnapshot(symbol)`
pub fn mock_snapshot(symbol: &str) -> Value {
    let n = now();
    let base = mock_base(symbol);
    let last = mock_price_at(symbol, n);
    let kr = is_kr_symbol(symbol);
    let step = if kr { 10f64.max(js_round(last * 0.0007 / 10.0) * 10.0) } else { 0.01f64.max(last * 0.0008) };
    let (mut asks, mut bids) = (vec![], vec![]);
    for i in 1..=10 {
        let fi = i as f64;
        asks.push(json!({"price": js_num(last + step * fi), "volume": js_num(500.0 + (hash_symbol(&format!("{symbol}a{i}")) % 9000) as f64)}));
        bids.push(json!({"price": js_num(last - step * fi), "volume": js_num(500.0 + (hash_symbol(&format!("{symbol}b{i}")) % 9000) as f64)}));
    }
    let trades: Vec<Value> = (0..40)
        .map(|i| {
            let at = n - i as f64 * 2500.0;
            json!({"price": js_num(mock_price_at(symbol, at)), "volume": js_num(1.0 + (hash_symbol(&format!("{symbol}{i}")) % 500) as f64), "timestamp": iso(at), "currency": cur(symbol)})
        })
        .collect();
    let ts = iso(n);
    let name = if kr { t("ui.339f36ccade7", &[("p0", symbol.to_string())]) } else { symbol.to_string() };
    json!({
        "prices": [{"symbol": symbol, "timestamp": ts, "lastPrice": js_num(last), "previousClose": js_num(mock_price_at(symbol, mock_bucket(n / 1000.0, "1d") * 1000.0)), "currency": cur(symbol)}],
        "orderbook": {"timestamp": ts, "currency": cur(symbol), "asks": asks, "bids": bids},
        "trades": trades,
        "limits": {"timestamp": ts, "upperLimitPrice": js_num(base * 1.3), "lowerLimitPrice": js_num(base * 0.7), "currency": cur(symbol)},
        "stocks": [{"symbol": symbol, "name": name, "englishName": symbol, "market": if kr { "KOSPI" } else { "NASDAQ" }, "securityType": "STOCK", "currency": cur(symbol), "status": "ACTIVE"}]
    })
}
/// `mockPortfolio()`
pub fn mock_portfolio() -> Value {
    json!({
        "accounts": [{"accountNo": "MOCK-0000", "accountSeq": 1, "accountType": "MOCK"}],
        "holdings": {
            "totalPurchaseAmount": {"krw": "12600000", "usd": "2200"},
            "marketValue": {"amount": {"krw": "13480000", "usd": "2360"}, "amountAfterCost": {"krw": "13460000", "usd": "2355"}},
            "profitLoss": {"amount": {"krw": "880000", "usd": "160"}, "amountAfterCost": {"krw": "860000", "usd": "155"}, "rate": "0.0698", "rateAfterCost": "0.0682"},
            "dailyProfitLoss": {"amount": {"krw": "121000", "usd": "18"}, "rate": "0.0091"},
            "items": [
                {"symbol": "005930", "name": l("ui.ff0586ef8e2d"), "marketCountry": "KR", "currency": "KRW", "quantity": "80", "lastPrice": "74500", "averagePurchasePrice": "69000", "marketValue": {"purchaseAmount": "5520000", "amount": "5960000", "amountAfterCost": "5950000"}, "profitLoss": {"amount": "440000", "amountAfterCost": "430000", "rate": "0.0797", "rateAfterCost": "0.0779"}, "dailyProfitLoss": {"amount": "64000", "rate": "0.0108"}, "cost": {"commission": "10000", "tax": null}},
                {"symbol": "000660", "name": l("ui.eed8bb5d0a96"), "marketCountry": "KR", "currency": "KRW", "quantity": "35", "lastPrice": "214000", "averagePurchasePrice": "202000", "marketValue": {"purchaseAmount": "7070000", "amount": "7490000", "amountAfterCost": "7470000"}, "profitLoss": {"amount": "420000", "amountAfterCost": "400000", "rate": "0.0594", "rateAfterCost": "0.0566"}, "dailyProfitLoss": {"amount": "57000", "rate": "0.0077"}, "cost": {"commission": "20000", "tax": null}}
            ]
        },
        "buyingPower": {"krw": {"currency": "KRW", "cashBuyingPower": "5200000"}, "usd": {"currency": "USD", "cashBuyingPower": "4100"}},
        "commissions": []
    })
}

// ---------------------------------------------------------------- importPreviousCredentials
/// `%APPDATA%` (`app.getPath('appData')`); `PENNY_APPDATA_DIR` overrides it (tests).
pub fn app_data_dir() -> PathBuf {
    std::env::var_os("PENNY_APPDATA_DIR").filter(|s| !s.is_empty()).or_else(|| std::env::var_os("APPDATA")).map(PathBuf::from).unwrap_or_default()
}
/// `importPreviousCredentials()`: re-wrap the user's own tossdesk-trader secret under this app's safeStorage key.
pub fn import_previous_credentials() {
    if truthy(public_settings().get("hasClientSecret")) {
        return;
    }
    let source = app_data_dir().join("tossdesk-trader");
    let old = read_json(&source.join("settings.json")).unwrap_or(json!({}));
    let enc = old.get("clientSecretEncrypted").and_then(|v| v.as_str()).unwrap_or("");
    if !truthy(old.get("clientId")) || !enc.starts_with("enc:") {
        return;
    }
    let _ = (|| -> Option<()> {
        let state = read_json(&source.join("Local State")).unwrap_or(json!({}));
        let wrapped = lenient_b64(state.get("os_crypt")?.get("encrypted_key")?.as_str()?);
        if wrapped.len() < 5 || &wrapped[..5] != b"DPAPI" {
            return None;
        }
        #[cfg(windows)]
        let mut key = crate::win32::unprotect(&wrapped[5..]).ok()?;
        #[cfg(not(windows))]
        let mut key: Vec<u8> = return None;
        let encrypted = lenient_b64(&enc[4..]);
        if encrypted.len() < 31 || &encrypted[..3] != b"v10" || key.len() != 32 {
            return None;
        }
        use aes_gcm::aead::{Aead as _, KeyInit as _};
        let cipher = aes_gcm::Aes256Gcm::new_from_slice(&key).ok()?;
        let nonce = aes_gcm::Nonce::from_slice(&encrypted[3..15]);
        let mut clear = cipher.decrypt(nonce, &encrypted[15..]).ok()?;
        let mut p = Map::new();
        p.insert("clientId".into(), old["clientId"].clone());
        p.insert("clientSecret".into(), json!(String::from_utf8_lossy(&clear).into_owned()));
        p.insert("mockMode".into(), old.get("mockMode").cloned().unwrap_or_else(crate::ipc::undef));
        p.insert("defaultSymbol".into(), old.get("defaultSymbol").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("NVDA")));
        let r = write_settings(&p);
        clear.iter_mut().for_each(|b| *b = 0);
        key.iter_mut().for_each(|b| *b = 0);
        r.ok().map(|_| ())
    })();
}
/// The first-run copy of the old profile's settings.json (registerToss with importPrevious !== false).
pub fn copy_previous_settings() {
    let target = settings_path();
    if target.exists() {
        return;
    }
    let old = read_json(&app_data_dir().join("tossdesk-trader").join("settings.json")).unwrap_or(json!({}));
    if truthy(old.get("clientId")) && truthy(old.get("clientSecretEncrypted")) {
        let mut m = Map::new();
        m.insert("clientId".into(), old["clientId"].clone());
        m.insert("clientSecretEncrypted".into(), old["clientSecretEncrypted"].clone());
        m.insert("mockMode".into(), old.get("mockMode").cloned().unwrap_or_else(crate::ipc::undef));
        m.insert("defaultSymbol".into(), old.get("defaultSymbol").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("NVDA")));
        m.insert("defaultInterval".into(), json!("15m"));
        let _ = replace_settings(&pretty(&Value::Object(m)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Nothing here may reach the network: the refusal comes before the token request.
    #[test]
    fn only_get_passes_while_orders_are_off() {
        for m in [json!("POST"), json!("post"), json!("DELETE"), json!("PUT"), json!("PATCH"), json!(" GET"), json!(["POST"]), json!(1)] {
            assert!(!is_get(&json!({"method": m})), "{m}");
        }
        for o in [json!({}), Value::Null, json!({"method": null}), json!({"method": ""}), json!({"method": "GET"}), json!({"method": "get"})] {
            assert!(is_get(&o), "{o}");
        }
        assert!(ORDERS_OFF);
    }
    #[test]
    fn exp_matches() {
        for x in [-0.4, -0.01, 0.0, 1e-9, 0.2, 0.35, 0.5, 1.0, 2.5] {
            assert!((js_exp(x) - x.exp()).abs() <= x.exp() * 4e-16, "{x}");
        }
    }
}
