//! Port of `discord-alerts.cjs` (channels `discord:status`, `discord:save`, `discord:test`; `notify()` for the alert
//! engines through `pub fn service()`). Same `discord-settings.json` (`{"version":1,"enabled":..,"encrypted":base64|null}`),
//! webhook URL rules (WHATWG URL via the `url` crate, `wait=true` added the URLSearchParams way), one-at-a-time sending
//! queue, 500-key duplicate memory, 100 pending limit, 10 s timeout, `redirect:'error'`, and the same messages.
//! HTTP goes through `penny_core::http` (so `PENNY_HTTP_REPLAY` fixtures work). The webhook is encrypted with the
//! host DPAPI (`ui_common`, same blob format as the sidecar's safeStorage).
//! Test hook: `PENNY_TEST_NOW_MS` fixes the embed `timestamp` and `lastSentAt` (contract tests need a stable request
//! body for the replay key). Otherwise identical; the ciphertext is random, so tests compare the decrypted URL.
//! Known differences: a stored webhook that cannot be opened yet (key vault still locked: the routes register before the
//! passphrase window) is tried again at every use. While it stays closed, "off" is saved around it and everything that
//! would erase it (or turn alerts on without it) is refused; a new webhook replaces it. The JS wrote `encrypted: null`.
use super::main_locale::t;
use super::ui_common::{b64, decrypt_string, encrypt_string, encryption_available, falsy, from_b64, js_stringify, raw_has, read_prop_err, to_number, write_atomic};
use crate::ipc::{Ctx, Router};
use crate::jsutil::{js_string, slice16};
use serde_json::{json, Map, Value};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

type R<T> = Result<T, String>;

fn l(k: &str) -> String {
    t(k, &[])
}

/// `validateWebhook(value)` -> the URL with `wait=true`.
pub fn validate_webhook(value: &str) -> R<String> {
    let mut u = url::Url::parse(super::ui_common::js_trim(value)).map_err(|_| l("ui.adbe4d8705c6"))?;
    static PATH: OnceLock<regex::Regex> = OnceLock::new();
    static DIGITS: OnceLock<regex::Regex> = OnceLock::new();
    let path_re = PATH.get_or_init(|| regex::Regex::new(r"^/api/(v[0-9]+/)?webhooks/[0-9]{15,22}/[A-Za-z0-9_-]{20,200}$").unwrap());
    let digits = DIGITS.get_or_init(|| regex::Regex::new(r"^[0-9]{15,22}$").unwrap());
    let pairs: Vec<(String, String)> = u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    let bad = u.scheme() != "https"
        || !matches!(u.host_str(), Some("discord.com") | Some("discordapp.com"))
        || u.port().is_some()
        || !u.username().is_empty()
        || u.password().is_some_and(|p| !p.is_empty())
        || !path_re.is_match(u.path())
        || u.fragment().is_some_and(|f| !f.is_empty())
        || pairs.iter().any(|(k, _)| k != "thread_id" && k != "wait")
        || pairs.iter().find(|(k, _)| k == "thread_id").is_some_and(|(_, v)| !digits.is_match(v));
    if bad {
        return Err(l("ui.b1e2234b4be3"));
    }
    // URLSearchParams.set('wait','true'): first one replaced, the others removed, else appended
    let mut out: Vec<(String, String)> = Vec::new();
    let mut done = false;
    for (k, v) in pairs {
        if k == "wait" {
            if !done {
                out.push((k, "true".into()));
                done = true;
            }
        } else {
            out.push((k, v));
        }
    }
    if !done {
        out.push(("wait".into(), "true".into()));
    }
    u.query_pairs_mut().clear().extend_pairs(out.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    Ok(u.to_string())
}

/// `Number(x).toLocaleString('ko-KR', {maximumFractionDigits: 8})` for a finite number.
pub fn ko_number(f: f64) -> String {
    let s = format!("{:.40}", f.abs());
    let (int, frac) = s.split_once('.').unwrap_or((&s, ""));
    let mut digits: Vec<u8> = int.bytes().chain(frac.bytes().take(8)).map(|b| b - b'0').collect();
    // round half away from zero on the exact decimal expansion
    if frac.as_bytes().get(8).is_some_and(|d| *d >= b'5') {
        let mut i = digits.len();
        loop {
            if i == 0 {
                digits.insert(0, 1);
                break;
            }
            i -= 1;
            if digits[i] == 9 {
                digits[i] = 0;
            } else {
                digits[i] += 1;
                break;
            }
        }
    }
    let n_int = digits.len() - frac.len().min(8);
    let int_part: String = digits[..n_int].iter().map(|d| (d + b'0') as char).collect();
    let mut frac_part: String = digits[n_int..].iter().map(|d| (d + b'0') as char).collect();
    while frac_part.ends_with('0') {
        frac_part.pop();
    }
    let int_part = int_part.trim_start_matches('0');
    let int_part = if int_part.is_empty() { "0" } else { int_part };
    let mut grouped = String::new();
    for (i, c) in int_part.chars().enumerate() {
        if i > 0 && (int_part.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    let sign = if f.is_sign_negative() { "-" } else { "" };
    if frac_part.is_empty() {
        format!("{sign}{grouped}")
    } else {
        format!("{sign}{grouped}.{frac_part}")
    }
}

fn now_ms() -> u64 {
    if let Some(v) = std::env::var("PENNY_TEST_NOW_MS").ok().and_then(|v| v.parse().ok()) {
        return v;
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}
/// `new Date(ms).toISOString()`
pub fn iso(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // civil from days (Howard Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3600, rem % 3600 / 60, rem % 60, ms % 1000)
}

struct State {
    /// the stored blob that did not open yet (None = nothing stored, or it is in `webhook`)
    sealed: Option<String>,
    saved: Map<String, Value>,
    webhook: String,
    last_error: String,
    last_sent_at: u64,
}

pub struct Discord {
    file: PathBuf,
    st: Mutex<State>,
    seen: Mutex<(VecDeque<String>, HashSet<String>)>,
    pending: AtomicUsize,
    queue: tokio::sync::Mutex<()>,
}

impl Discord {
    pub fn new(file: PathBuf) -> Discord {
        let saved = penny_core::user_json::read_object(&file).unwrap_or_default();
        let sealed = Self::stored(&saved);
        let mut st = State { sealed, saved, webhook: String::new(), last_error: String::new(), last_sent_at: 0 };
        Self::open(&file, &mut st);
        Discord {
            file,
            st: Mutex::new(st),
            seen: Mutex::new((VecDeque::new(), HashSet::new())),
            pending: AtomicUsize::new(0),
            queue: tokio::sync::Mutex::new(()),
        }
    }
    fn stored(saved: &Map<String, Value>) -> Option<String> {
        saved.get("encrypted").filter(|e| !falsy(e)).map(js_string)
    }
    /// Opens the stored webhook if that was not possible before; false = it is still closed.
    fn open(file: &std::path::Path, s: &mut State) -> bool {
        let Some(enc) = &s.sealed else { return true };
        let Ok(text) = decrypt_string(&from_b64(enc)) else {
            if penny_core::user_json::read_object(file).and_then(|m| Self::stored(&m)).as_ref() == Some(enc) {
                return false;
            }
            s.sealed = None; // wiped meanwhile (credential wipe, vault reset)
            return true;
        };
        s.webhook = validate_webhook(&text).unwrap_or_default();
        s.sealed = None;
        true
    }
    fn status_of(s: &State) -> Value {
        json!({"configured": !s.webhook.is_empty(), "enabled": !s.webhook.is_empty() && s.saved.get("enabled") == Some(&json!(true)), "lastSentAt": s.last_sent_at, "lastError": s.last_error})
    }
    pub fn status(&self) -> Value {
        let mut s = self.st.lock().unwrap();
        Self::open(&self.file, &mut s);
        Self::status_of(&s)
    }
    /// `save(patch)`; `raw` = tagged argument (key presence), `patch` = plain value (`undefined` already replaced by `{}`).
    pub fn save(&self, raw: &Value, patch: &Value) -> R<Value> {
        if patch.is_null() {
            return Err(read_prop_err(patch, "remove"));
        }
        let mut s = self.st.lock().unwrap();
        let open = Self::open(&self.file, &mut s);
        let mut url = s.webhook.clone();
        if patch.get("remove") == Some(&json!(true)) {
            url = String::new();
        } else {
            match patch.get("webhook") {
                None | Some(Value::Null) => {}
                Some(Value::String(w)) => {
                    if !super::ui_common::js_trim(w).is_empty() {
                        url = validate_webhook(w)?;
                    }
                }
                Some(_) => return Err("patch.webhook?.trim is not a function".into()),
            }
        }
        let enabled = if raw_has(raw, "enabled") { patch.get("enabled").cloned().unwrap_or(Value::Null) } else { json!(s.saved.get("enabled") == Some(&json!(true))) };
        let Some(enabled) = enabled.as_bool() else { return Err(l("ui.3eedced3b588")) };
        // a stored webhook that cannot be opened is kept: only "off" can be saved around it
        let kept = if !open && url.is_empty() { s.sealed.clone() } else { None };
        if kept.is_some() && (enabled || patch.get("remove") == Some(&json!(true))) {
            return Err(l("ui.434f0a2c87b2"));
        }
        if enabled && url.is_empty() {
            return Err(l("ui.1b69093302ac"));
        }
        if !url.is_empty() && !encryption_available() {
            return Err(l("ui.c9f8d0628db7"));
        }
        let enc = if let Some(k) = &kept { json!(k) } else if url.is_empty() { Value::Null } else { json!(b64(&encrypt_string(&url)?)) };
        let next = json!({"version": 1, "enabled": !url.is_empty() && enabled, "encrypted": enc});
        if let Some(d) = self.file.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        write_atomic(&self.file, ".tmp", &js_stringify(&next))?;
        s.saved = next.as_object().cloned().unwrap();
        s.webhook = url;
        s.sealed = kept;
        s.last_error = String::new();
        Ok(Self::status_of(&s))
    }

    fn body(payload: &Value) -> Value {
        let g = |k: &str| payload.get(k).cloned().unwrap_or(Value::Null);
        let title = if falsy(&g("title")) { l("ui.b77b8fce32a5") } else { js_string(&g("title")) };
        let message = if falsy(&g("message")) { String::new() } else { js_string(&g("message")) };
        let place: Vec<String> = [g("symbol"), g("interval")].iter().filter(|v| !falsy(v)).map(js_string).collect();
        let place = slice16(&place.join(" · "), 100);
        let place = if place.is_empty() { l("ui.3da5c18d8ba0") } else { place };
        let price = match payload.get("price") {
            Some(v) => to_number(v),
            None => f64::NAN,
        };
        let price = if price.is_finite() { ko_number(price) } else { "—".into() };
        json!({"username": "Penny Chart", "allowed_mentions": {"parse": []}, "embeds": [{
            "title": slice16(&title, 256), "description": slice16(&message, 3000), "color": 4886754,
            "fields": [{"name": l("ui.95e576da664c"), "value": place}, {"name": l("ui.628609e0d9e4"), "value": price}],
            "timestamp": iso(now_ms()), "footer": {"text": l("ui.ed31e61d91c3")}
        }]})
    }

    async fn post(target: &str, body: &Value) -> R<u16> {
        let req = penny_core::http::Request::post(target, js_stringify(body).into_bytes()).header("Content-Type", "application/json").timeout(10000).manual_redirect();
        let r = penny_core::http::send(req).await.map_err(|e| e.to_string())?;
        // fetch redirect:'error': a redirect status with a Location is a network error
        if [301, 302, 303, 307, 308].contains(&r.status) && r.header("location").is_some() {
            return Err("redirect".into());
        }
        Ok(r.status)
    }

    /// `send(payload, {test})`
    pub async fn send(&self, payload: &Value, test: bool) -> Value {
        let target = {
            let mut s = self.st.lock().unwrap();
            Self::open(&self.file, &mut s);
            if s.webhook.is_empty() || (!test && falsy(s.saved.get("enabled").unwrap_or(&Value::Null))) {
                return json!({"delivered": false, "disabled": true});
            }
            let g = |k: &str| payload.get(k).cloned().unwrap_or(Value::Null);
            let key = Value::Array(["provider", "alertId", "symbol", "interval", "fingerprint", "time"].iter().map(|k| g(k)).collect()).to_string();
            let mut seen = self.seen.lock().unwrap();
            if !test && seen.1.contains(&key) {
                return json!({"delivered": false, "duplicate": true});
            }
            if self.pending.load(Ordering::SeqCst) >= 100 {
                s.last_error = l("ui.8e5dd0e6ed01");
                return json!({"delivered": false, "error": s.last_error});
            }
            if !test {
                seen.0.push_back(key.clone());
                seen.1.insert(key);
                while seen.0.len() > 500 {
                    if let Some(k) = seen.0.pop_front() {
                        seen.1.remove(&k);
                    }
                }
            }
            self.pending.fetch_add(1, Ordering::SeqCst);
            s.webhook.clone()
        };
        let _turn = self.queue.lock().await;
        let body = Self::body(payload);
        let res = Self::post(&target, &body).await;
        self.pending.fetch_sub(1, Ordering::SeqCst);
        let mut s = self.st.lock().unwrap();
        match res {
            Ok(code) if (200..300).contains(&code) => {
                s.last_sent_at = now_ms();
                s.last_error = String::new();
                json!({"delivered": true})
            }
            Ok(code) => {
                s.last_error = match code {
                    429 => l("ui.36adb09aba40"),
                    404 => l("ui.20d57c4c051f"),
                    _ => t("ui.34459a7bd083", &[("p0", code.to_string())]),
                };
                json!({"delivered": false, "error": s.last_error})
            }
            Err(_) => {
                s.last_error = l("ui.c2489f02f5f2");
                json!({"delivered": false, "error": s.last_error})
            }
        }
    }
    /// `notify(payload)` for the alert engines.
    pub async fn notify(&self, payload: &Value) -> Value {
        self.send(payload, false).await
    }
    pub async fn test(&self) -> Value {
        self.send(&json!({"title": l("ui.655213262227"), "message": l("ui.e58defaad471")}), true).await
    }
}

fn cell() -> &'static RwLock<Option<Arc<Discord>>> {
    static C: OnceLock<RwLock<Option<Arc<Discord>>>> = OnceLock::new();
    C.get_or_init(|| RwLock::new(None))
}
/// `app.openalgoDiscord` for other Rust modules.
pub fn service() -> Option<Arc<Discord>> {
    cell().read().unwrap().clone()
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let file = ctx.user_data.join("discord-settings.json");
    *cell().write().unwrap() = Some(Arc::new(Discord::new(file.clone())));
    let wrap = |v: Value| json!({"ok": true, "data": v});
    r.handle("discord:status", move |_c| async move { Ok(wrap(service().unwrap().status())) });
    r.handle("discord:save", |c| async move {
        let raw = c.args.first().cloned().unwrap_or_else(crate::ipc::undef);
        let raw = if crate::ipc::is_undef(&raw) { json!({}) } else { raw };
        let patch = crate::ipc::unwrap(raw.clone());
        Ok(super::ui_common::envelope(service().unwrap().save(&raw, &patch)))
    });
    r.handle("discord:test", move |_c| async move { Ok(wrap(service().unwrap().test().await)) });
    if super::ui_common::harness(ctx) {
        r.handle("__s10ui:discord-notify", |c| async move {
            let p = crate::ipc::unwrap(c.arg(0).clone());
            Ok(service().unwrap().notify(&p).await)
        });
        r.handle("__s10ui:discord-reload", move |_c| {
            let file = file.clone();
            async move {
                *cell().write().unwrap() = Some(Arc::new(Discord::new(file)));
                Ok(Value::Null)
            }
        });
        r.handle("__s10ui:discord-validate", |c| async move { Ok(super::ui_common::envelope(validate_webhook(&js_string(c.arg(0))).map(Value::String))) });
        r.handle("__s10ui:ko-number", |c| async move {
            let f = if c.arg(0).get("$n") == Some(&json!("-0")) { -0.0 } else { c.arg(0).as_f64().unwrap_or(0.0) };
            Ok(json!(ko_number(f)))
        });
    }
}
