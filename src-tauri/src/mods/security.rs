//! Port of `security.cjs`: app-lock policy and `security:state|configure|lock|unlock|recover`.
//! Same `security.json` bytes (key order: defaults, then the file's keys; `hash` dropped at load; compact JSON),
//! same scrypt PIN hash (N=16384, r=8, p=1, 32 bytes, salt = the 32-hex-char string as UTF-8), same messages.
//!
//! Pub API (replaces `app.openalgoSecurity` for other Rust modules):
//! - `locked() -> bool`   (`app.openalgoSecurity.locked`; the app lock was removed in 2.0.49, so it stays false,
//!   exactly as in the JS: `lock()` never locks and `startup` is forced off at load)
//! - `minimize() -> bool` (`app.openalgoSecurity.minimize` = locked && saved.minimize)
//! - `status() -> Value`, `broadcast(&ctx)` (sends `security:changed` + `window:render-visibility` to every window)
//! - `allowed_while_locked(channel)`: the JS wraps every `ipcMain.handle` so that, while locked, channels other than
//!   `security:*` and 4 listed ones answer `{ok:false,error:{message:L("ui.404177150a00")}}`. Since `locked()` is
//!   always false this never fires; the host router may call `locked_reply(channel)` to keep the rule.
//! - `set_wipe_hook(f)` / `set_restart_hook(f)`: what `unlock` (5 wrong PINs with wipeOnFailure) and `recover` call.
//!   STAGE10-TODO(credential-policy): `require('./credential-policy.cjs').wipe(root)` lives in another batch; until the
//!   integrator sets the hook, `wipe` is a no-op. STAGE10-TODO(main.rs): restart = `app.relaunch()` + background quit.
//!
//! Differences: `boot(w, load)` is not ported (locked is always false and `initialPin` always false, so boot just
//! loads the main page: main.rs does that). The `powerMonitor` 'lock-screen' listener is not ported (it only calls the
//! no-op `lock` and re-broadcasts unchanged state). TypeErrors from Node's scrypt on non-string PINs use Node's text
//! for numbers only.
use super::main_locale::l;
use super::sec_common::{hex, js_number, now_ms, num, random_bytes};
use crate::ipc::{is_undef, Call, Ctx, Router};
use crate::jsutil::{js_num, js_string};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

type R<T> = Result<T, String>;

pub struct LockPolicy {
    pub root: PathBuf,
    file: PathBuf,
    pub saved: Map<String, Value>,
    pub locked: bool,
    pub reason: String,
    pub failures: Value,
    pub blocked_until: Value,
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(x) => !is_undef(x),
    }
}
fn or0(v: Option<&Value>) -> Value {
    if truthy(v) { v.unwrap().clone() } else { json!(0) }
}
/// the IPC codec drops object keys whose value is undefined
fn strip_undef(v: &mut Value) {
    if let Value::Object(m) = v {
        m.retain(|_, x| !is_undef(x));
    }
}
fn four_digits(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Node's scryptSync(password,...) argument check
fn scrypt_password(v: &Value) -> R<Vec<u8>> {
    match v {
        Value::String(s) => Ok(s.as_bytes().to_vec()),
        Value::Number(n) => Err(format!(
            "The \"password\" argument must be of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView. Received type number ({})",
            js_string(&Value::Number(n.clone()))
        )),
        _ => Err("The \"password\" argument must be of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView.".into()),
    }
}

pub fn scrypt32(pin: &[u8], salt: &[u8]) -> Vec<u8> {
    let params = scrypt::Params::new(14, 8, 1, 32).unwrap();
    let mut out = vec![0u8; 32];
    scrypt::scrypt(pin, salt, &params, &mut out).unwrap();
    out
}

impl LockPolicy {
    pub fn new(root: &Path) -> Self {
        let file = root.join("security.json");
        let mut saved = Map::new();
        for (k, v) in [("startup", json!(false)), ("idleEnabled", json!(false)), ("idleMinutes", json!(10)), ("minimize", json!(true)), ("wipeOnFailure", json!(false))] {
            saved.insert(k.into(), v);
        }
        // `{...defaults, ...JSON.parse(file)}` (a parse error leaves `{}`)
        if let Some(v) = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            match v {
                Value::Object(m) => {
                    for (k, x) in m {
                        saved.insert(k, x);
                    }
                }
                Value::Array(a) => {
                    for (i, x) in a.into_iter().enumerate() {
                        saved.insert(i.to_string(), x);
                    }
                }
                Value::String(s) => {
                    for (i, c) in s.chars().enumerate() {
                        saved.insert(i.to_string(), json!(c.to_string()));
                    }
                }
                _ => {}
            }
        }
        saved.shift_remove("hash");
        saved.insert("startup".into(), json!(false));
        saved.insert("idleEnabled".into(), json!(false));
        let failures = or0(saved.get("failures"));
        let blocked_until = or0(saved.get("blockedUntil"));
        LockPolicy { root: root.into(), file, saved, locked: false, reason: String::new(), failures, blocked_until }
    }
    pub fn persist(&self) -> R<()> {
        let tmp = PathBuf::from(format!("{}.tmp", self.file.display()));
        std::fs::write(&tmp, super::sec_common::stringify(&Value::Object(self.saved.clone()))).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.file).map_err(|e| e.to_string())
    }
    fn g(&self, k: &str) -> Value {
        self.saved.get(k).cloned().unwrap_or_else(crate::ipc::undef)
    }
    pub fn status(&self) -> Value {
        let mut v = json!({"startup": self.g("startup"), "idleEnabled": self.g("idleEnabled"), "idleMinutes": self.g("idleMinutes"), "minimize": self.g("minimize"),
            "wipeOnFailure": self.g("wipeOnFailure"), "hasPin": truthy(self.saved.get("hash")), "locked": self.locked, "reason": self.reason,
            "failures": self.failures, "blockedUntil": self.blocked_until});
        strip_undef(&mut v);
        v
    }
    fn valid(&self, pin: &Value) -> R<bool> {
        let shown = if is_undef(pin) { "undefined".to_string() } else { js_string(pin) };
        if !four_digits(&shown) {
            return Ok(false);
        }
        let pw = scrypt_password(pin)?;
        let salt = self.saved.get("salt").map(js_string).unwrap_or_default();
        let calc = scrypt32(&pw, salt.as_bytes());
        let stored = super::sec_common::node_hex_decode(&self.saved.get("hash").map(js_string).unwrap_or_default());
        use subtle::ConstantTimeEq as _;
        Ok(calc.len() == stored.len() && bool::from(calc.ct_eq(&stored)))
    }
    pub fn configure(&mut self, p: &Value) -> R<Value> {
        let mut next = self.saved.clone();
        if self.locked {
            return Err(l("ui.10b07bbf507b"));
        }
        let get = |k: &str| -> R<Value> {
            if p.is_null() {
                return Err(format!("Cannot read properties of null (reading '{k}')"));
            }
            Ok(p.get(k).cloned().unwrap_or_else(crate::ipc::undef))
        };
        if truthy(next.get("hash")) && !self.valid(&get("currentPin")?)? {
            return Err(l("ui.3dab27da5b48"));
        }
        let pin = get("pin")?;
        if truthy(Some(&pin)) {
            let confirm = get("confirmPin")?;
            let same = match (&pin, &confirm) {
                (Value::Array(_) | Value::Object(_), _) => false, // distinct objects are never ===
                (a, b) => a == b,
            };
            if !four_digits(&js_string(&pin)) || !same {
                return Err(l("ui.83b9d3188815"));
            }
            let salt = hex(&random_bytes(16));
            next.insert("salt".into(), json!(salt));
            let pw = scrypt_password(&pin)?;
            next.insert("hash".into(), json!(hex(&scrypt32(&pw, salt.as_bytes()))));
        }
        let obj = p.as_object();
        for k in ["startup", "idleEnabled", "minimize", "wipeOnFailure"] {
            if let Some(v) = obj.and_then(|m| m.get(k)) {
                let Value::Bool(_) = v else { return Err(l("ui.f7eb20f83cdf")) };
                next.insert(k.into(), v.clone());
            }
        }
        if let Some(v) = obj.and_then(|m| m.get("idleMinutes")) {
            let m = if is_undef(v) { f64::NAN } else { js_number(v) };
            if !m.is_finite() || m < 1.0 || m > 240.0 {
                return Err(l("ui.2f042f59d970"));
            }
            next.insert("idleMinutes".into(), num(m));
        }
        if truthy(next.get("startup")) && !truthy(next.get("hash")) {
            return Err(l("ui.55e8b7f70347"));
        }
        next.insert("setupDone".into(), json!(true));
        self.saved = next;
        self.persist()?;
        Ok(self.status())
    }
    /// app lock removed in 2.0.49: never locks
    pub fn lock(&mut self) -> Value {
        self.status()
    }
    /// Ok((status or {wiped:true}, wiped))
    pub fn unlock(&mut self, pin: &str) -> R<(Value, bool)> {
        if now_ms() < js_number(&self.blocked_until) {
            return Err(l("ui.962ae10a0f92"));
        }
        if truthy(self.saved.get("hash")) && !self.valid(&json!(pin))? {
            let f = js_number(&self.failures) + 1.0;
            self.failures = num(f);
            self.saved.insert("failures".into(), self.failures.clone());
            if f % 5.0 == 0.0 {
                self.blocked_until = num(now_ms() + 30000.0);
                self.saved.insert("blockedUntil".into(), self.blocked_until.clone());
            }
            self.persist()?;
            if truthy(self.saved.get("wipeOnFailure")) && f >= 5.0 {
                wipe(&self.root);
                return Ok((json!({"wiped": true}), true));
            }
            return Err(format!("{}{}{}", l("ui.9d925e75d755"), js_num(f), l("ui.39b8a9288730")));
        }
        self.failures = json!(0);
        self.blocked_until = json!(0);
        self.saved.insert("failures".into(), json!(0));
        self.saved.insert("blockedUntil".into(), json!(0));
        self.persist()?;
        self.locked = false;
        Ok((self.status(), false))
    }
}

// ---------------- process-wide state (`app.openalgoSecurity`) ----------------

static POLICY: OnceLock<Mutex<LockPolicy>> = OnceLock::new();
static LAST_UNLOCK: Mutex<f64> = Mutex::new(0.0);
type Hook = Box<dyn Fn(&Path) + Send + Sync>;
static WIPE: OnceLock<Hook> = OnceLock::new();
static RESTART: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// STAGE10-TODO(credential-policy): integrator sets `credential_policy::wipe`.
pub fn set_wipe_hook(f: impl Fn(&Path) + Send + Sync + 'static) {
    let _ = WIPE.set(Box::new(f));
}
/// STAGE10-TODO(main.rs): `app.relaunch(); app.openalgoBackground.quit()`.
pub fn set_restart_hook(f: impl Fn() + Send + Sync + 'static) {
    let _ = RESTART.set(Box::new(f));
}
fn wipe(root: &Path) {
    if let Some(f) = WIPE.get() {
        f(root)
    }
}
fn restart() {
    if let Some(f) = RESTART.get() {
        f()
    }
}

fn policy() -> Option<std::sync::MutexGuard<'static, LockPolicy>> {
    POLICY.get().map(|m| m.lock().unwrap())
}
pub fn locked() -> bool {
    policy().is_some_and(|p| p.locked)
}
pub fn minimize() -> bool {
    policy().is_some_and(|p| p.locked && truthy(p.saved.get("minimize")))
}
pub fn status() -> Value {
    policy().map(|p| p.status()).unwrap_or(Value::Null)
}
pub fn allowed_while_locked(channel: &str) -> bool {
    channel.starts_with("security:") || ["window:render-visibility", "app:background-state", "app:quit", "alerts:notify"].contains(&channel)
}
/// Some(reply) when the JS ipcMain.handle wrapper would refuse the channel (locked and not allowed).
pub fn locked_reply(channel: &str) -> Option<Value> {
    (locked() && !allowed_while_locked(channel)).then(|| json!({"ok": false, "error": {"message": l("ui.404177150a00")}}))
}

/// `broadcast()`: every window gets `security:changed` and `window:render-visibility`.
pub fn broadcast(ctx: &Ctx) {
    let st = status();
    let (lk, mz) = (locked(), minimize());
    let Some(app) = ctx.app.as_ref() else {
        // contract-test harness: its fake electron has one visible, not minimized window (id 1)
        ctx.emit(1, "security:changed", vec![st.clone()]);
        ctx.emit(1, "window:render-visibility", vec![json!({"visible": !(lk && mz), "minimized": lk && mz})]);
        return;
    };
    use tauri::{Emitter as _, Manager as _};
    for (label, w) in app.webview_windows() {
        let visible = w.is_visible().unwrap_or(false) && !(lk && mz);
        let minimized = w.is_minimized().unwrap_or(false) || (lk && mz);
        for (ch, args) in [("security:changed", json!([st])), ("window:render-visibility", json!([{"visible": visible, "minimized": minimized}]))] {
            let payload = json!({"ch": ch, "args": args.to_string()});
            let _ = app.emit_to(tauri::EventTarget::webview_window(label.clone()), "penny-ipc", payload);
        }
    }
}

fn language(root: &Path) -> Value {
    let read = |p: PathBuf| -> Option<Value> {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()?;
        if v.is_null() {
            return None; // `null.language` throws
        }
        Some(v.get("language").cloned().unwrap_or_else(crate::ipc::undef))
    };
    if let Some(v) = read(root.join("app-preferences.json")) {
        return v;
    }
    if let Some(v) = read(resources_path().join("install-language.json")) {
        return v;
    }
    json!("ko")
}

/// `process.resourcesPath` as the sidecar sets it.
pub fn resources_path() -> PathBuf {
    match std::env::var_os("PENNY_RESOURCES_PATH").filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => crate::host::app_root().join("rust-host").join("resources"),
    }
}

fn arg_p(c: &Call) -> Value {
    // `async(_e, p={})`: only undefined becomes {}
    match c.args.first() {
        None => json!({}),
        Some(v) if is_undef(v) => json!({}),
        Some(v) => v.clone(),
    }
}

fn run(ctx: &Ctx, name: &str, p: &Value) -> R<Value> {
    let Some(m) = POLICY.get() else { return Err("security not initialised".into()) };
    match name {
        "state" => {
            let mut st = m.lock().unwrap().status();
            let root = m.lock().unwrap().root.clone();
            st["initialPin"] = json!(false);
            st["language"] = language(&root);
            strip_undef(&mut st);
            Ok(st)
        }
        "configure" => {
            let r = m.lock().unwrap().configure(p)?;
            broadcast(ctx);
            Ok(r)
        }
        "lock" => {
            let r = m.lock().unwrap().lock();
            broadcast(ctx);
            Ok(r)
        }
        "unlock" => {
            if p.is_null() {
                return Err("Cannot read properties of null (reading 'pin')".into());
            }
            let pin = p.get("pin").filter(|v| truthy(Some(v))).map(js_string).unwrap_or_default();
            let r = m.lock().unwrap().unlock(&pin);
            *LAST_UNLOCK.lock().unwrap() = now_ms();
            let (r, wiped) = r?;
            if wiped {
                restart();
                return Ok(r);
            }
            broadcast(ctx);
            // app.emit('security:unlocked'): only boot() listened (never armed: not locked at start)
            Ok(r)
        }
        "recover" => {
            let mut g = m.lock().unwrap();
            if !g.locked || !truthy(g.saved.get("wipeOnFailure")) {
                return Err(l("ui.f4eade547441"));
            }
            wipe(&g.root);
            for (k, v) in [("startup", json!(false)), ("hash", Value::Null), ("salt", Value::Null), ("failures", json!(0)), ("blockedUntil", json!(0))] {
                g.saved.insert(k.into(), v);
            }
            g.persist()?;
            drop(g);
            restart();
            Ok(json!({"wiped": true}))
        }
        _ => unreachable!(),
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let _ = POLICY.set(Mutex::new(LockPolicy::new(&ctx.user_data)));
    *LAST_UNLOCK.lock().unwrap() = now_ms();
    for name in ["state", "configure", "lock", "unlock", "recover"] {
        r.handle(&format!("security:{name}"), move |c| async move {
            let p = arg_p(&c);
            Ok(match run(&c.ctx, name, &p) {
                Ok(data) => json!({"ok": true, "data": data}),
                Err(m) => json!({"ok": false, "error": {"message": m}}),
            })
        });
    }
    // idle timer (1 s): with idleEnabled and the system idle long enough the JS calls the no-op lock() and broadcasts
    if ctx.app.is_some() {
        let ctx = ctx.clone();
        tauri::async_runtime::spawn(async move {
            let mut t = tokio::time::interval(std::time::Duration::from_secs(1));
            loop {
                t.tick().await;
                let fire = policy().is_some_and(|p| {
                    let mins = js_number(&p.saved.get("idleMinutes").cloned().unwrap_or(Value::Null));
                    truthy(p.saved.get("idleEnabled")) && !p.locked && now_ms() - *LAST_UNLOCK.lock().unwrap() >= mins * 60000.0 && system_idle_secs() >= mins * 60.0
                });
                if fire {
                    if let Some(mut p) = policy() {
                        p.lock();
                    }
                    broadcast(&ctx);
                }
            }
        });
    }
}

/// `powerMonitor.getSystemIdleTime()` (seconds)
fn system_idle_secs() -> f64 {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::SystemInformation::GetTickCount;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
        let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        if GetLastInputInfo(&mut li).as_bool() {
            return (GetTickCount().wrapping_sub(li.dwTime) / 1000) as f64;
        }
    }
    0.0
}
