//! Shared helpers of the stage-10 `agents2` batch (trading_agents, trading_agents_window, social_feed): JS value
//! semantics the ported code needs (`Number(x)`, `Math.round`, `toFixed`, `toPrecision`, template-string `${x}`,
//! property access on any value, JS regexes with JS `\s` / ASCII `\b`), local-time dates like `new Date(ms).getDate()`,
//! and host access (the main window, `executeJavaScript` there through the shim, another Rust channel through the
//! host router, contract-test mode).
#![allow(dead_code)]
use crate::ipc::Ctx;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

// ------------------------------------------------------------------ JS values

/// `v.k` on any JS value (None = undefined; only objects have own properties here).
pub fn get<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    match v {
        Some(Value::Object(o)) => o.get(k),
        _ => None,
    }
}
/// JS truthiness (None = undefined).
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        _ => true,
    }
}
/// `a || b` on values.
pub fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if truthy(a) {
        a
    } else {
        b
    }
}
/// `Number(v)` (None = undefined -> NaN).
pub fn number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(x) => super::ui_common::to_number(x),
    }
}
/// `Number.isFinite(v)`: numbers only.
pub fn finite(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        _ => None,
    }
}
/// Template-string / `String(v)` conversion (None = "undefined").
pub fn tpl(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(x) => crate::jsutil::js_string(x),
    }
}
/// JS number as a JSON value (integers as integers, NaN / Infinity as null like JSON.stringify).
pub fn jnum(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        if f == 0.0 {
            return Value::from(0);
        }
        Value::from(f as i64)
    } else {
        serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
    }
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
/// `x.toFixed(d)`
pub fn to_fixed(x: f64, d: usize) -> String {
    super::ai_common::to_fixed(x, d)
}
/// `x.toPrecision(p)` (1 <= p <= 100)
pub fn to_precision(x: f64, p: usize) -> String {
    if !x.is_finite() {
        return crate::jsutil::js_num(x);
    }
    if x == 0.0 {
        return if p > 1 { format!("0.{}", "0".repeat(p - 1)) } else { "0".into() };
    }
    let neg = x < 0.0;
    let s = format!("{:.150e}", x.abs());
    let (mant, exp) = s.split_once('e').unwrap();
    let mut e: i64 = exp.parse().unwrap();
    let all: Vec<u8> = mant.bytes().filter(|b| b.is_ascii_digit()).map(|b| b - b'0').collect();
    let mut digs: Vec<u8> = all[..p].to_vec();
    if all.get(p).is_some_and(|d| *d >= 5) {
        let mut i = p;
        loop {
            if i == 0 {
                digs.insert(0, 1);
                digs.truncate(p);
                e += 1;
                break;
            }
            i -= 1;
            if digs[i] == 9 {
                digs[i] = 0;
            } else {
                digs[i] += 1;
                break;
            }
        }
    }
    let ds: String = digs.iter().map(|d| (b'0' + d) as char).collect();
    let body = if e < -6 || e >= p as i64 {
        let mut m = ds[..1].to_string();
        if p > 1 {
            m.push('.');
            m.push_str(&ds[1..]);
        }
        format!("{m}e{}{}", if e >= 0 { "+" } else { "-" }, e.abs())
    } else if e >= 0 {
        let k = e as usize + 1;
        if k < p {
            format!("{}.{}", &ds[..k], &ds[k..])
        } else {
            ds
        }
    } else {
        format!("0.{}{}", "0".repeat((-e - 1) as usize), ds)
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}
/// `String(x)` of a number
pub fn num_str(x: f64) -> String {
    crate::jsutil::js_num(x)
}
/// JS `s.trim()`
pub fn trim(s: &str) -> &str {
    super::ui_common::js_trim(s)
}
/// `JSON.stringify(v)` / `JSON.stringify(v, null, n)`
pub fn stringify(v: &Value, indent: Option<usize>) -> String {
    super::ai_common::js_json(v, indent)
}

// ------------------------------------------------------------------ regexes

/// JS `\s` (WhiteSpace + LineTerminator).
pub const WS: &str = r"\t\n\x0B\x0C\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}";

/// A JS regex source in Rust syntax: `\s` / `\S` become the JS sets, `\d` ASCII, `\b` ASCII. Patterns are written so
/// that the rest of the syntax means the same in both engines (no look-behind, `.` written out where it matters).
pub fn re(src: &str) -> regex::Regex {
    static C: OnceLock<Mutex<HashMap<String, regex::Regex>>> = OnceLock::new();
    let mut g = C.get_or_init(Default::default).lock().unwrap();
    if let Some(r) = g.get(src) {
        return r.clone();
    }
    let mut out = String::new();
    let mut in_class = 0usize;
    let mut it = src.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' => {
                let n = it.next().unwrap_or('\\');
                match n {
                    's' => {
                        if in_class > 0 {
                            out.push_str(WS)
                        } else {
                            out.push_str(&format!("[{WS}]"))
                        }
                    }
                    'S' => out.push_str(&format!("[^{WS}]")),
                    'd' => out.push_str(if in_class > 0 { "0-9" } else { "[0-9]" }),
                    'b' => out.push_str("(?-u:\\b)"),
                    _ => {
                        out.push('\\');
                        out.push(n);
                    }
                }
            }
            '[' => {
                in_class += 1;
                out.push(c);
                if it.peek() == Some(&'^') {
                    out.push(it.next().unwrap());
                }
                if it.peek() == Some(&']') {
                    // a literal ']' first in a class is not valid JS anyway; keep as is
                }
            }
            ']' if in_class > 0 => {
                in_class -= 1;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    let r = regex::Regex::new(&out).unwrap_or_else(|e| panic!("regex {src}: {e}"));
    g.insert(src.to_string(), r.clone());
    r
}
/// `/x/.test(s)`
pub fn test(src: &str, s: &str) -> bool {
    re(src).is_match(s)
}

// ------------------------------------------------------------------ dates (local time like JS Date)

pub fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}
/// (year, month 1-12, day, hour, minute, second) of `new Date(ms)` in the machine's time zone.
pub fn local_parts(ms: f64) -> (i64, i64, i64, i64, i64, i64) {
    let ts = jiff::Timestamp::from_millisecond(ms as i64).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let z = ts.to_zoned(jiff::tz::TimeZone::system());
    (z.year() as i64, z.month() as i64, z.day() as i64, z.hour() as i64, z.minute() as i64, z.second() as i64)
}
pub fn pad2(n: i64) -> String {
    format!("{n:02}")
}
/// `new Date(ms).toISOString()`
pub fn iso(ms: f64) -> String {
    super::ai_common::iso(ms).unwrap_or_default()
}
/// `Date.parse(s)` for the ISO shapes the app writes (NaN otherwise).
pub fn date_parse(s: &str) -> f64 {
    penny_core::history_store::util::parse_date(s)
}
/// `Date.parse(d + 'T00:00:00Z')` for `YYYY-MM-DD` (V8: month 1-12, day 1-31, no month-length check).
pub fn day_ms(d: &str) -> f64 {
    let b = d.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return f64::NAN;
    }
    let (Ok(y), Ok(m), Ok(dd)) = (d[0..4].parse::<i64>(), d[5..7].parse::<i64>(), d[8..10].parse::<i64>()) else { return f64::NAN };
    if !(1..=12).contains(&m) || !(1..=31).contains(&dd) {
        return f64::NAN;
    }
    // day overflow (Feb 30) rolls into the next month like V8's MakeDay
    let days = days_from_civil(y, m, 1) + dd - 1;
    days as f64 * 86_400_000.0
}
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ------------------------------------------------------------------ host

/// Contract-test mode: headless harness with `PENNY_S10_TEST=1`.
pub fn test_mode(ctx: &Ctx) -> bool {
    ctx.app.is_none() && std::env::var("PENNY_S10_TEST").as_deref() == Ok("1")
}

/// The main window (`renderer/index.html`), as `root` of the JS modules. Headless harness: window 1.
pub fn main_window(ctx: &Ctx) -> Option<u64> {
    let Some(app) = ctx.app.as_ref() else { return Some(1) };
    use tauri::Manager as _;
    let mut ids: Vec<(u64, String)> = app
        .webview_windows()
        .iter()
        .map(|(l, w)| (crate::wins::win_id(l), w.url().map(|u| u.path().to_string()).unwrap_or_default()))
        .filter(|(id, _)| *id > 0)
        .collect();
    ids.sort();
    ids.into_iter().find(|(_, p)| p == "/index.html" || p.ends_with("/renderer/index.html")).map(|(id, _)| id)
}
pub fn window(ctx: &Ctx, win: u64) -> Option<tauri::WebviewWindow> {
    use tauri::Manager as _;
    ctx.app.as_ref()?.get_webview_window(&crate::wins::label(win))
}
/// `win.restore(); win.show(); win.focus()`
pub fn bring_up(ctx: &Ctx, win: u64) {
    if let Some(w) = window(ctx, win) {
        if w.is_minimized().unwrap_or(false) {
            let _ = w.unminimize();
        }
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// `webContents.executeJavaScript(code)` in an app window (through the shim's `__pennyEval`, which awaits promises);
/// the value comes back JSON-decoded with codec tags unwrapped.
pub async fn execute_js(ctx: &Ctx, win: u64, code: &str) -> Result<Value, String> {
    let app = ctx.app.as_ref().ok_or("no window")?;
    let host = crate::host::host(app).ok_or("no host")?;
    let r = crate::wins::eval(&host, &serde_json::json!({"win": win, "code": code}))
        .await
        .map_err(|e| e.get("message").and_then(Value::as_str).unwrap_or("eval failed").to_string())?;
    let text = r.as_str().unwrap_or("null");
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    Ok(crate::ipc::unwrap(v))
}

/// Another Rust-owned IPC channel, called like the renderer would (`{ok,data}` envelopes are left to the caller).
/// None when there is no host (headless harness) or nobody answers the channel.
pub async fn call_channel(ctx: &Arc<Ctx>, ch: &str, args: Vec<Value>) -> Option<Result<Value, String>> {
    let app = ctx.app.as_ref()?;
    let host = crate::host::host(app)?;
    let raw = Value::Array(args.into_iter().map(crate::ipc::wrap).collect()).to_string();
    let r = host.router.invoke(&host.ctx, 0, ch, &raw).await?;
    Some(match r {
        Ok(s) => Ok(crate::ipc::unwrap(serde_json::from_str(&s).unwrap_or(Value::Null))),
        Err(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("error").to_string()),
    })
}
/// `{ok:true,data}` -> data, `{ok:false,error:{message}}` -> Err(message) (as `api.get` would have thrown).
pub fn open_envelope(r: Result<Value, String>) -> Result<Value, String> {
    let v = r?;
    if v.get("ok") == Some(&Value::Bool(true)) {
        Ok(v.get("data").cloned().unwrap_or(Value::Null))
    } else {
        Err(v.pointer("/error/message").map(|m| tpl(Some(m))).unwrap_or_else(|| "error".into()))
    }
}
/// `{ok:true,data}` / `{ok:false,error:{message}}` for an IPC reply.
pub fn envelope(r: Result<Value, String>) -> Value {
    match r {
        Ok(v) => serde_json::json!({"ok": true, "data": crate::ipc::wrap(v)}),
        Err(m) => serde_json::json!({"ok": false, "error": {"message": m}}),
    }
}
/// Object from pairs, keeping order.
pub fn obj(pairs: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    Value::Object(m)
}

// ------------------------------------------------------------------ clock / randomness (test hooks)

static TEST_NOW: Mutex<Option<f64>> = Mutex::new(None);
static TEST_RANDOM: Mutex<Option<f64>> = Mutex::new(None);
/// `Date.now()` (a fixed value in the contract test)
pub fn clock() -> f64 {
    TEST_NOW.lock().unwrap().unwrap_or_else(now_ms)
}
/// `Math.random()` (a fixed value in the contract test)
pub fn random() -> f64 {
    if let Some(r) = *TEST_RANDOM.lock().unwrap() {
        return r;
    }
    let mut b = [0u8; 8];
    let _ = getrandom::getrandom(&mut b);
    (u64::from_le_bytes(b) >> 11) as f64 / (1u64 << 53) as f64
}
pub fn set_test_clock(now: Option<f64>, random: Option<f64>) {
    *TEST_NOW.lock().unwrap() = now;
    *TEST_RANDOM.lock().unwrap() = random;
}
/// `x.toString(36)` for a finite non-negative number (V8's DoubleToRadixCString).
pub fn radix36(value: f64) -> String {
    const CH: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let radix = 36.0;
    let mut integer = value.floor();
    let mut fraction = value - integer;
    let next_up = |x: f64| f64::from_bits(x.to_bits() + 1);
    let mut delta = 0.5 * (next_up(value) - value);
    delta = delta.max(next_up(0.0));
    let mut frac: Vec<u8> = vec![];
    if fraction >= delta {
        loop {
            fraction *= radix;
            delta *= radix;
            let digit = fraction as usize;
            frac.push(CH[digit]);
            fraction -= digit as f64;
            if (fraction > 0.5 || (fraction == 0.5 && digit & 1 == 1)) && fraction + delta > 1.0 {
                // round up, propagating carries
                loop {
                    match frac.pop() {
                        None => {
                            integer += 1.0;
                            break;
                        }
                        Some(c) => {
                            let d = if c > b'9' { (c - b'a' + 10) as usize } else { (c - b'0') as usize };
                            if d + 1 < 36 {
                                frac.push(CH[d + 1]);
                                break;
                            }
                        }
                    }
                }
                break;
            }
            if fraction < delta {
                break;
            }
        }
    }
    let mut int: Vec<u8> = vec![];
    let mut i = integer;
    loop {
        let r = (i % radix) as usize;
        int.push(CH[r]);
        i = ((i - r as f64) / radix).floor();
        if i <= 0.0 {
            break;
        }
    }
    int.reverse();
    let mut s = String::from_utf8(int).unwrap();
    if !frac.is_empty() {
        s.push('.');
        s.push_str(std::str::from_utf8(&frac).unwrap());
    }
    s
}
