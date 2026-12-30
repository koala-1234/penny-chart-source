//! Shared helpers of the stage-10 `ui` batch (presentation, shelf_schema, clipboard_image, discord_alerts, ai_settings,
//! grok_settings, credential_policy, attach_unzip, data_diagnostics, watch_defaults): JS value semantics
//! (`JSON.stringify` number format, `Number(x)`, `String.prototype.trim`, falsy), raw-argument key presence
//! (`'k' in obj` / `Object.hasOwn` also see keys whose value is `undefined`, which `ipc::unwrap` drops) and
//! DPAPI as the sidecar's `safeStorage` does it (`rust-host/electron/dpapi.cjs`: raw CryptProtectData blob,
//! description "Penny Chart").
use serde_json::Value;

/// `JSON.stringify(v)`: numbers in JS form (`1.0` -> `1`, `1e21` -> `1e+21`), everything else as serde_json.
pub fn js_stringify(v: &Value) -> String {
    let mut out = String::new();
    write_js(v, None, 0, &mut out);
    out
}
/// `JSON.stringify(v, null, 2)`.
pub fn js_stringify_pretty(v: &Value) -> String {
    let mut out = String::new();
    write_js(v, Some(2), 0, &mut out);
    out
}
fn write_js(v: &Value, indent: Option<usize>, depth: usize, out: &mut String) {
    let nl = |out: &mut String, d: usize| {
        if let Some(n) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(n * d));
        }
    };
    match v {
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f.is_finite() {
                out.push_str(&crate::jsutil::js_num(f))
            } else {
                out.push_str("null")
            }
        }
        Value::Array(a) => {
            if a.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                nl(out, depth + 1);
                write_js(x, indent, depth + 1, out);
            }
            nl(out, depth);
            out.push(']');
        }
        Value::Object(o) => {
            if o.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, (k, x)) in o.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                nl(out, depth + 1);
                out.push_str(&serde_json::to_string(k).unwrap_or_default());
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                write_js(x, indent, depth + 1, out);
            }
            nl(out, depth);
            out.push('}');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// JS number as a JSON value: integral values become integers so they print like JS.
pub fn num(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        Value::from(f as i64)
    } else {
        serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
    }
}

/// JS whitespace for `trim()` (Rust's `trim` misses U+FEFF).
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// JS falsy (`undefined` is represented by a missing value / Null).
pub fn falsy(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64().is_none_or(|f| f == 0.0 || f.is_nan()),
        Value::String(s) => s.is_empty(),
        _ => false,
    }
}

/// `Number(v)` (v present; `undefined` -> NaN is the caller's business).
pub fn to_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => str_to_number(s),
        Value::Array(_) => str_to_number(&crate::jsutil::js_string(v)),
        Value::Object(_) => f64::NAN,
    }
}
/// JS StringToNumber.
pub fn str_to_number(s: &str) -> f64 {
    let t = js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    for (p, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(d) = t.strip_prefix(p) {
            if d.is_empty() || !d.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            return d.chars().fold(0.0, |a, c| a * radix as f64 + c.to_digit(radix).unwrap() as f64);
        }
    }
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    if body == "Infinity" {
        return if t.starts_with('-') { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    // decimal literal only: digits, optional '.', optional exponent (Rust's parser would also take "inf"/"nan")
    let ok = {
        let (mant, exp) = match body.find(['e', 'E']) {
            Some(i) => (&body[..i], Some(&body[i + 1..])),
            None => (body, None),
        };
        let digits = mant.chars().filter(|c| c.is_ascii_digit()).count();
        let dots = mant.chars().filter(|&c| c == '.').count();
        let mant_ok = digits > 0 && dots <= 1 && mant.chars().all(|c| c.is_ascii_digit() || c == '.');
        let exp_ok = exp.is_none_or(|e| {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && e.chars().all(|c| c.is_ascii_digit())
        });
        mant_ok && exp_ok
    };
    if !ok {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// `Number.isInteger(v)`.
pub fn is_integer(v: &Value) -> bool {
    v.as_f64().is_some_and(|f| f.is_finite() && f.fract() == 0.0)
}

/// Raw (still tagged) argument: the object inside a `$o` wrapper, or the value itself.
fn raw_obj(raw: &Value) -> Option<&serde_json::Map<String, Value>> {
    let o = raw.as_object()?;
    if o.len() == 1 {
        if let Some(Value::Object(inner)) = o.get("$o") {
            return Some(inner);
        }
    }
    Some(o)
}
/// `'k' in arg` / `Object.hasOwn(arg, k)` on the raw tagged argument (true also for a key holding `undefined`).
pub fn raw_has(raw: &Value, k: &str) -> bool {
    !crate::ipc::is_undef(raw) && raw_obj(raw).is_some_and(|o| o.contains_key(k))
}

/// TypeError text of `null.k` / `undefined.k`.
pub fn read_prop_err(raw: &Value, k: &str) -> String {
    let what = if raw.is_null() { "null" } else { "undefined" };
    format!("Cannot read properties of {what} (reading '{k}')")
}

/// `{ok:true,data}` / `{ok:false,error:{message}}` envelope used by most handlers.
pub fn envelope(r: Result<Value, String>) -> Value {
    match r {
        Ok(data) => serde_json::json!({"ok": true, "data": crate::ipc::wrap(data)}),
        Err(message) => serde_json::json!({"ok": false, "error": {"message": message}}),
    }
}

// ---- safeStorage of the Rust host: `crate::safe_storage` (DPAPI, or the key vault in strong mode) ----
/// `safeStorage.isEncryptionAvailable()`.
pub fn encryption_available() -> bool {
    crate::safe_storage::available()
}
/// `safeStorage.encryptString(s)`.
pub fn encrypt_string(s: &str) -> Result<Vec<u8>, String> {
    crate::safe_storage::encrypt_string(s)
}
/// `safeStorage.decryptString(b)`; Electron os_crypt data ('v10'/'v11') is refused like the sidecar does.
pub fn decrypt_string(b: &[u8]) -> Result<String, String> {
    crate::safe_storage::decrypt_string(b)
}
pub fn b64(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}
/// `Buffer.from(s, 'base64')` (lenient like Node: ignores invalid characters and missing padding).
pub fn from_b64(s: &str) -> Vec<u8> {
    use base64::Engine as _;
    let body = s.split('=').next().unwrap_or("");
    let mut clean: String = body.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '-' | '_')).collect();
    clean = clean.replace('-', "+").replace('_', "/");
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    base64::engine::general_purpose::STANDARD_NO_PAD.decode(clean).unwrap_or_default()
}

/// Write `<file>.tmp` then rename over `<file>` (the JS modules' save pattern).
pub fn write_atomic(file: &std::path::Path, tmp_suffix: &str, text: &str) -> Result<(), String> {
    penny_core::user_json::before_replace(file).map_err(|e| e.to_string())?;
    let mut tmp = file.as_os_str().to_owned();
    tmp.push(tmp_suffix);
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, file).map_err(|e| e.to_string())
}

/// Test channels exist only in the headless contract harness (`--ipc-harness`, no AppHandle).
pub fn harness(ctx: &crate::ipc::Ctx) -> bool {
    ctx.app.is_none()
}
