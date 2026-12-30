//! Shared helpers of the stage-10 `market` batch (financial-data, sec-data, cftc-cot, stock-news, previous-close,
//! options-chain, seasonality-data, sctr-universe, breadth-universe, crypto-backend, coin-flow, market-widgets,
//! desk-services and the market channels main.cjs registers itself). Not a JS module of its own.
//! - `{ok, data}` / `{ok:false, error:{message}}` envelopes, JS falsy rules for `p||{}` and `p?.k`.
//! - the clock: `Date.now()`, frozen by `PENNY_FIXED_NOW_MS` in contract tests (same switch as penny_core::mkt_util).
//! - safeStorage as the sidecar's fake electron did it (`rust-host/electron/dpapi.cjs`): a raw DPAPI blob, base64 in
//!   the settings files. `isEncryptionAvailable()` is always true on Windows.
//! - the renderer-frame check of financial-data / sec-data (`senderFrame.url` is file://.../renderer/): every window the
//!   host bridges serves the app's own pages, so the check always passes here (same choice as error_log.rs).
use serde_json::{json, Value};
use std::path::Path;

/// `Date.now()`; `PENNY_FIXED_NOW_MS` freezes it for the contract tests.
pub fn now_ms() -> f64 {
    if let Ok(v) = std::env::var("PENNY_FIXED_NOW_MS") {
        if let Ok(n) = v.parse::<f64>() {
            return n;
        }
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

/// JS truthiness of a JSON value (tags already unwrapped).
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => !crate::ipc::is_undef(v),
    }
}

/// The first argument as plain JSON (`undefined` -> null).
pub fn arg(c: &crate::ipc::Call, i: usize) -> Value {
    crate::ipc::unwrap(c.arg(i).clone())
}

/// `p||{}`
pub fn or_obj(p: Value) -> Value {
    if truthy(&p) {
        p
    } else {
        json!({})
    }
}

/// `p?.k` (null when p is not an object or k is missing)
pub fn field<'a>(p: &'a Value, k: &str) -> &'a Value {
    p.get(k).unwrap_or(&Value::Null)
}

/// `String(x||'')`
pub fn str_or_empty(v: &Value) -> String {
    if truthy(v) {
        crate::jsutil::js_string(v)
    } else {
        String::new()
    }
}

pub fn ok(v: Value) -> Value {
    json!({"ok": true, "data": crate::ipc::wrap(v)})
}
pub fn fail(msg: impl Into<String>) -> Value {
    json!({"ok": false, "error": {"message": msg.into()}})
}
/// `try{return {ok:true,data:await fn()}}catch(e){return {ok:false,error:{message:e.message}}}`
pub fn envelope(r: Result<Value, String>) -> Value {
    match r {
        Ok(v) => ok(v),
        Err(e) => fail(e),
    }
}

/// `{key: L(key)}` JSON for the penny_core services that take their localized texts per call.
pub fn msgs_json(keys: &[&str]) -> String {
    let m: serde_json::Map<String, Value> = keys.iter().map(|k| (k.to_string(), Value::String(super::main_locale::l(k)))).collect();
    Value::Object(m).to_string()
}

/// `-new Date().getTimezoneOffset()`: minutes east of UTC of this machine now.
pub fn local_offset_min() -> i64 {
    let now = jiff::Timestamp::now();
    (jiff::tz::TimeZone::system().to_offset(now).seconds() / 60) as i64
}

/// `fs.writeFileSync(file+'.tmp', text); fs.renameSync(file+'.tmp', file)`
pub fn write_replace(file: &Path, bytes: &[u8]) -> Result<(), String> {
    penny_core::user_json::before_replace(file).map_err(|e| e.to_string())?;
    let mut t = file.as_os_str().to_os_string();
    t.push(".tmp");
    std::fs::write(&t, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&t, file).map_err(|e| e.to_string())
}

/// `JSON.parse(fs.readFileSync(file))`, None on any failure.
pub fn read_json(file: &Path) -> Option<Value> {
    let b = std::fs::read(file).ok()?;
    serde_json::from_slice(&b).ok()
}

/// The text of the SyntaxError `JSON.parse(text)` throws in V8. Only the common shapes are reproduced
/// (empty input, an unexpected token with V8's 10-character context); other V8 messages are not, and serde's
/// error position can differ from V8's inside long texts.
pub fn json_parse_error(text: &str) -> String {
    let t = text.trim_matches(|c: char| c == ' ' || c == '\t' || c == '\n' || c == '\r');
    if t.is_empty() {
        return "Unexpected end of JSON input".into();
    }
    let e = match serde_json::from_str::<Value>(text) {
        Err(e) => e,
        Ok(_) => return String::new(),
    };
    let bad = text.lines().nth(e.line().saturating_sub(1)).and_then(|l| l.chars().nth(e.column().saturating_sub(1))).unwrap_or('?');
    if e.is_eof() {
        return "Unexpected end of JSON input".into();
    }
    // V8: a source under 21 UTF-16 units is quoted whole, else 10 units each side of the error position
    let mut off = 0usize;
    for (i, l) in text.split('\n').enumerate() {
        if i + 1 == e.line() {
            off += e.column().saturating_sub(1).min(l.len());
            break;
        }
        off += l.len() + 1;
    }
    while off > 0 && !text.is_char_boundary(off) {
        off -= 1;
    }
    let u: Vec<u16> = text.encode_utf16().collect();
    let (n, pos) = (u.len(), text[..off.min(text.len())].encode_utf16().count());
    if n < 21 {
        return format!("Unexpected token '{bad}', \"{text}\" is not valid JSON");
    }
    let (start, end) = (pos.saturating_sub(10), (pos + 10).min(n));
    let sub = String::from_utf16_lossy(&u[start..end]);
    format!(
        "Unexpected token '{bad}', {}\"{sub}\"{} is not valid JSON",
        if start > 0 { "..." } else { "" },
        if end < n { "..." } else { "" }
    )
}

/// Electron `safeStorage` as the sidecar provided it (raw DPAPI, current user).
pub mod secure {
    use base64::Engine as _;
    pub fn available() -> bool {
        cfg!(windows)
    }
    /// `safeStorage.encryptString(v).toString('base64')` (through `crate::safe_storage`: the key vault applies)
    pub fn encrypt(v: &str) -> Result<String, String> {
        crate::safe_storage::encrypt_string(v).map(|b| base64::engine::general_purpose::STANDARD.encode(b))
    }
    /// `safeStorage.decryptString(Buffer.from(b64,'base64'))`, '' on any failure (every caller catches and uses '')
    pub fn decrypt(b64: &str) -> String {
        let cleaned: String = b64.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/').collect();
        let Ok(raw) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned.as_bytes()) else { return String::new() };
        crate::safe_storage::decrypt_string(&raw).unwrap_or_default()
    }
}

/// Open an https link in the default browser (`shell.openExternal`). The harness has no app: nothing to open.
pub fn open_external(ctx: &crate::ipc::Ctx, url: &str) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt as _;
    match &ctx.app {
        Some(app) => app.opener().open_url(url, None::<&str>).map_err(|e| e.to_string()),
        None => Ok(()),
    }
}
