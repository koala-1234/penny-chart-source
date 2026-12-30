//! Port of `vault.cjs` (strong, optional protection of every stored API key / webhook) to the Tauri host.
//! Crypto, passphrase policy and vault.json validation come from rust-core (`penny_core::vault`, already contract-tested
//! against the JS); this file is the state machine, the safeStorage hook (`crate::safe_storage`), the IPC channels and the
//! start-up unlock window.
//!
//! Differences from the JS, all because the Rust host has no Electron os_crypt:
//! - Standard-mode blobs are raw Windows DPAPI (what the sidecar's fake electron already wrote), so "a DPAPI blob" is
//!   'v10' (Electron) OR a raw DPAPI blob. In the sidecar build the JS only knew 'v10', so turning strong mode on moved no
//!   secret and the inventory counted none.
//! - `requireOsCrypt` (waiting up to 20 s for Electron's `Local State` key) is skipped: the pepper is DPAPI-protected
//!   directly and is durable as soon as vault.json is written. In the sidecar build the wait always failed (WebView2 keeps
//!   its `Local State` elsewhere), so strong mode could not be enabled at all.
use crate::ipc::{Call, Ctx, Router};
use crate::mods::main_locale::l;
use crate::mods::ui_common::{b64, from_b64, js_stringify, js_stringify_pretty, write_atomic};
use crate::mods::win_common as wc;
use penny_core::vault as core;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const AAD_SECRET: &[u8] = b"penny-vault/secret/v1";
const AAD_KEY: &[u8] = b"penny-vault/data-key/v1";

struct Vault {
    dir: PathBuf,
    file: PathBuf,
    st: Mutex<St>,
    busy: AtomicBool,
    /// the start-up unlock window and the pending `start()` answer (true = quit)
    win: Mutex<Option<u64>>,
    finish: Mutex<Option<tokio::sync::oneshot::Sender<bool>>>,
}
#[derive(Default)]
struct St {
    /// parsed vault.json, `{"corrupt":true}` if unreadable, None in standard mode
    meta: Option<Value>,
    /// the data key while unlocked
    dk: Option<Vec<u8>>,
    /// the data key after the vault was turned off: modules may still hold (and write back) vault blobs until the app ends
    retired: Option<Vec<u8>>,
    skipped: bool,
}
impl St {
    fn strong(&self) -> bool {
        self.meta.as_ref().is_some_and(|m| m.get("corrupt").is_some_and(truthy) || m.get("mode").and_then(Value::as_str) == Some("strong"))
    }
    fn corrupt(&self) -> bool {
        self.meta.as_ref().is_some_and(|m| m.get("corrupt").is_some_and(truthy))
    }
    fn num(&self, k: &str) -> f64 {
        self.meta.as_ref().and_then(|m| m.get(k)).and_then(Value::as_f64).unwrap_or(0.0)
    }
    fn set(&mut self, k: &str, v: Value) {
        if let Some(Value::Object(m)) = self.meta.as_mut() {
            m.insert(k.into(), v);
        }
    }
    fn lock_now(&mut self) {
        if let Some(mut k) = self.dk.take() {
            k.fill(0);
        }
    }
    fn drop_retired(&mut self) {
        if let Some(mut k) = self.retired.take() {
            k.fill(0);
        }
    }
    /// the key that opens vault blobs
    fn open_key(&self) -> Option<&Vec<u8>> {
        self.dk.as_ref().or(self.retired.as_ref())
    }
}

static VAULT: OnceLock<Arc<Vault>> = OnceLock::new();

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}
fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}
/// An error that may carry `retryAfterMs` (the JS sets `e.retryAfterMs`).
struct VErr(String, f64);
impl From<String> for VErr {
    fn from(s: String) -> Self {
        VErr(s, 0.0)
    }
}
type VR<T> = Result<T, VErr>;
fn locked_msg() -> String {
    l("ui.434f0a2c87b2")
}

// ---------------------------------------------------------------- passphrase policy
fn assess(input: &str) -> Value {
    let extra: Vec<String> = ["ui.e861734b49bb", "ui.81973897c757", "ui.425250f9d057", "ui.e8153e8625d8"].iter().map(|k| l(k)).collect();
    let r = core::assess(input, &extra);
    let base = |message: String| json!({"length": r.length, "bits": 0, "score": 0, "ok": false, "message": message});
    match r.code {
        "short" => return base(format!("{}{}{}", l("ui.465c75be03fa"), r.length, l("ui.e0ba6ba60e1f"))),
        "repeat" => return base(l("ui.077f29d8f220")),
        "sequence" => return base(l("ui.dab6897ba761")),
        _ => {}
    }
    let message = if r.ok {
        if r.score == 4 { l("ui.004d3864ab59") } else { l("ui.92f5b65939ce") }
    } else if r.hits > 0 {
        l("ui.1e08d455896a")
    } else {
        l("ui.55dd1d2567d7")
    };
    json!({"length": r.length, "bits": r.bits, "score": r.score, "ok": r.ok, "message": message})
}
/// `String(input ?? '')`
fn str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(x) if crate::ipc::is_undef(x) => String::new(),
        Some(x) => crate::jsutil::js_string(x),
    }
}
/// `String(v)` (undefined -> "undefined")
fn js_str(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(x) if crate::ipc::is_undef(x) => "undefined".into(),
        Some(x) => crate::jsutil::js_string(x),
    }
}
/// `Number(v)` for the wipeAfter option
fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => *b as u8 as f64,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() { 0.0 } else { t.parse::<f64>().unwrap_or(f64::NAN) }
        }
        Some(_) => f64::NAN,
    }
}

// ---------------------------------------------------------------- blobs
fn is_dpapi(b: &[u8]) -> bool {
    core::is_dpapi_blob(b) || crate::safe_storage::is_raw_dpapi(b)
}
fn seal(dk: &[u8], text: &str) -> Result<Vec<u8>, String> {
    let mut out = core::MAGIC.to_vec();
    out.extend(core::gcm_seal(dk, text.as_bytes(), AAD_SECRET, None)?);
    Ok(out)
}
fn open(dk: Option<&Vec<u8>>, blob: &[u8]) -> Result<String, String> {
    let dk = dk.ok_or_else(locked_msg)?;
    core::gcm_open(dk, &blob[core::MAGIC.len()..], AAD_SECRET).map(|v| String::from_utf8_lossy(&v).into_owned())
}

/// safeStorage hooks (vault.cjs `install()`)
fn hook_enc(s: &str) -> Option<Result<Vec<u8>, String>> {
    let v = VAULT.get()?;
    let st = v.st.lock().unwrap();
    if !st.strong() {
        return None;
    }
    Some(match &st.dk {
        None => Err(locked_msg()),
        Some(dk) => seal(dk, s),
    })
}
fn hook_dec(b: &[u8]) -> Option<Result<String, String>> {
    if !core::is_vault_blob(b) {
        return None;
    }
    Some(match VAULT.get() {
        None => Err(locked_msg()),
        Some(v) => open(v.st.lock().unwrap().open_key(), b),
    })
}

// ---------------------------------------------------------------- secret files
const B64_MIN: usize = 20;
/// `/^(?:enc:)?[A-Za-z0-9+/]{20,}={0,2}$/`
fn b64_shape(v: &str) -> bool {
    let body = v.strip_prefix("enc:").unwrap_or(v);
    let t = body.trim_end_matches('=');
    body.len() - t.len() <= 2 && t.len() >= B64_MIN && t.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/')
}
fn secretish(k: &str) -> bool {
    let k = k.to_lowercase();
    ["secret", "token", "key", "encrypted", "webhook"].iter().any(|w| k.contains(w))
}
struct Counter {
    n: u32,
    failed: u32,
}
/// vault.cjs `mapValue`; `f` returns Ok(None) for "not mine", Err for a blob it could not convert.
fn map_value(v: &Value, key: &str, f: &dyn Fn(&[u8]) -> Result<Option<Vec<u8>>, String>, legacy: Option<&dyn Fn(&str) -> Result<Vec<u8>, String>>, c: &mut Counter) -> Value {
    match v {
        Value::String(s) => {
            if let (true, Some(lp)) = (s.starts_with("b64:") && secretish(key), legacy) {
                let text = String::from_utf8_lossy(&from_b64(&s[4..])).into_owned();
                return match lp(&text) {
                    Ok(out) => {
                        c.n += 1;
                        json!(format!("enc:{}", b64(&out)))
                    }
                    Err(_) => v.clone(),
                };
            }
            if b64_shape(s) {
                let prefix = if s.starts_with("enc:") { "enc:" } else { "" };
                let buf = from_b64(&s[prefix.len()..]);
                match f(&buf) {
                    Ok(Some(out)) => {
                        c.n += 1;
                        return json!(format!("{prefix}{}", b64(&out)));
                    }
                    Ok(None) => {}
                    Err(_) => c.failed += 1,
                }
            }
            v.clone()
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| map_value(x, key, f, legacy, c)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), map_value(x, k, f, legacy, c))).collect()),
        _ => v.clone(),
    }
}

impl Vault {
    fn load(&self) {
        let mut st = self.st.lock().unwrap();
        st.meta = None;
        if !self.file.exists() {
            return;
        }
        st.meta = Some(match std::fs::read_to_string(&self.file) {
            Ok(text) if core::validate_meta(&text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({"corrupt": true})),
            _ => json!({"corrupt": true}),
        });
    }
    fn persist(&self, st: &St) -> Result<(), String> {
        let mut m = st.meta.clone().unwrap_or(json!({}));
        if let Some(o) = m.as_object_mut() {
            o.insert("updated".into(), json!(wc::iso_now()));
        }
        write_atomic(&self.file, ".tmp", &js_stringify_pretty(&m))
    }

    /// `to_strong` converts the SECRET_FILES; the other way converts every vault blob of the profile folder: string values
    /// of all top-level *.json files and files that are one sealed text (relay.json). If one blob cannot be opened nothing
    /// is written (`partial` = write what opens).
    fn migrate(&self, st: &St, to_strong: bool, partial: bool) -> Result<Value, String> {
        let dk = st.open_key().cloned();
        let f = |buf: &[u8]| -> Result<Option<Vec<u8>>, String> {
            if to_strong {
                if !is_dpapi(buf) {
                    return Ok(None);
                }
                let plain = crate::safe_storage::raw_decrypt(buf)?;
                seal(dk.as_deref().ok_or_else(locked_msg)?, &plain).map(Some)
            } else {
                if !core::is_vault_blob(buf) {
                    return Ok(None);
                }
                let plain = open(dk.as_ref(), buf)?;
                crate::safe_storage::raw_encrypt(&plain).map(Some)
            }
        };
        let legacy_fn = |text: &str| seal(dk.as_deref().ok_or_else(locked_msg)?, text);
        let legacy: Option<&dyn Fn(&str) -> Result<Vec<u8>, String>> = if to_strong { Some(&legacy_fn) } else { None };
        let mut c = Counter { n: 0, failed: 0 };
        let mut plans = Vec::new();
        let names: Vec<String> = if to_strong {
            core::SECRET_FILES.iter().map(|n| n.to_string()).collect()
        } else {
            let rd = std::fs::read_dir(&self.dir).map_err(|e| e.to_string())?;
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| {
                    let n = n.to_lowercase();
                    n.ends_with(".json") && n != "vault.json"
                })
                .collect()
        };
        for name in names {
            let file = self.dir.join(name);
            let bytes = match penny_core::user_json::read_bytes(&file) {
                Ok(b) => b,
                // held by another program: it may hold sealed keys, so turning the vault off now would lose them
                Err(e) if e.kind() != std::io::ErrorKind::NotFound && file.is_file() => {
                    c.failed += 1;
                    continue;
                }
                Err(_) => continue,
            };
            let text = String::from_utf8_lossy(&bytes);
            if !to_strong && !text.contains(core::B64_MARK) {
                continue;
            }
            let (json, whole) = match serde_json::from_str::<Value>(&text) {
                Ok(v) => (v, false),
                Err(_) if !to_strong && b64_shape(text.trim()) => (json!(text.trim()), true),
                Err(_) => continue,
            };
            let before = c.n;
            let next = map_value(&json, "", &f, legacy, &mut c);
            if c.n != before {
                let out = match next.as_str() {
                    Some(s) if whole => s.to_string(),
                    _ if text.contains('\n') => js_stringify_pretty(&next),
                    _ => js_stringify(&next),
                };
                plans.push((file, out));
            }
        }
        if !to_strong && c.failed > 0 && !partial {
            return Ok(json!({"changed": 0, "failed": c.failed, "files": 0}));
        }
        let files = plans.len();
        for (file, text) in plans {
            write_atomic(&file, ".tmp", &text)?;
        }
        Ok(json!({"changed": c.n, "failed": c.failed, "files": files}))
    }

    fn inventory(&self) -> Value {
        fn walk(v: &Value, k: &str, c: &mut (u32, u32, u32)) {
            match v {
                Value::String(s) => {
                    if s.starts_with("b64:") && secretish(k) {
                        c.2 += 1;
                        return;
                    }
                    if b64_shape(s) {
                        let b = from_b64(s.strip_prefix("enc:").unwrap_or(s));
                        if core::is_vault_blob(&b) {
                            c.1 += 1;
                        } else if is_dpapi(&b) {
                            c.0 += 1;
                        }
                    }
                }
                Value::Array(a) => a.iter().for_each(|x| walk(x, k, c)),
                Value::Object(o) => o.iter().for_each(|(kk, x)| walk(x, kk, c)),
                _ => {}
            }
        }
        let labels = |name: &str| -> String {
            match name {
                "settings.json" => l("ui.24dca714433f"),
                "alpaca.json" => "Alpaca API".into(),
                "broker-settings.json" => l("ui.77e133f69663"),
                "discord-settings.json" => l("ui.c72a4b423b4c"),
                "grok-connection.json" | "grok-settings.json" => l("ui.143be600942f"),
                "ai-settings.json" => l("ui.c9f94d75a724"),
                "fmp-settings.json" => "FMP API".into(),
                "dart-settings.json" => "DART API".into(),
                "coinflow-settings.json" => "Coinalyze API".into(),
                n => n.into(),
            }
        };
        let mut rows = Vec::new();
        for name in core::SECRET_FILES {
            let Ok(text) = std::fs::read_to_string(self.dir.join(name)) else { continue };
            let Ok(json) = serde_json::from_str::<Value>(&text) else { continue };
            let mut c = (0, 0, 0);
            walk(&json, "", &mut c);
            if c.0 + c.1 + c.2 > 0 {
                rows.push(json!({"file": name, "label": labels(name), "dpapi": c.0, "vault": c.1, "plain": c.2}));
            }
        }
        Value::Array(rows)
    }

    /// pepper (DPAPI) + scrypt/HKDF -> unwrap the data key. Err(true, msg) = the pepper could not be opened.
    async fn unwrap(meta: &Value, passphrase: String) -> Result<Vec<u8>, (bool, String)> {
        let pepper_txt = crate::safe_storage::raw_decrypt(&from_b64(meta["pepper"].as_str().unwrap_or(""))).map_err(|_| (true, l("ui.b78c2968ccd9")))?;
        let mut pepper = from_b64(&pepper_txt);
        let salt = from_b64(meta["salt"].as_str().unwrap_or(""));
        let wrapped = from_b64(meta["wrapped"].as_str().unwrap_or(""));
        let k = &meta["kdf"];
        let (n, r, p) = (k["N"].as_u64().unwrap_or(0), k["r"].as_u64().unwrap_or(0) as u32, k["p"].as_u64().unwrap_or(0) as u32);
        let res = tokio::task::spawn_blocking(move || {
            let kek = core::derive_kek(&passphrase, &salt, &pepper, n, r, p);
            pepper.fill(0);
            let kek = kek?;
            if !wrapped.starts_with(core::WRAP_MAGIC) {
                return Err(core::ERR_CORRUPT.to_string());
            }
            core::gcm_open(&kek, &wrapped[core::WRAP_MAGIC.len()..], AAD_KEY).map(|v| v.to_vec())
        })
        .await
        .map_err(|e| (false, e.to_string()))?;
        res.map_err(|e| (false, e))
    }
    async fn wrap_new(passphrase: String, key: Vec<u8>) -> Result<Map<String, Value>, String> {
        tokio::task::spawn_blocking(move || {
            let salt = core::random_bytes(32)?;
            let mut pepper = core::random_bytes(32)?;
            let kek = core::derive_kek(&passphrase, &salt, &pepper, 131072, 8, 1);
            let pepper_b64 = b64(&pepper);
            pepper.fill(0);
            let kek = kek?;
            let mut wrapped = core::WRAP_MAGIC.to_vec();
            wrapped.extend(core::gcm_seal(&kek, &key, AAD_KEY, None)?);
            let mut m = Map::new();
            m.insert("kdf".into(), json!({"alg": "scrypt", "N": 131072, "r": 8, "p": 1}));
            m.insert("salt".into(), json!(b64(&salt)));
            m.insert("pepper".into(), json!(b64(&crate::safe_storage::raw_encrypt(&pepper_b64)?)));
            m.insert("wrapped".into(), json!(b64(&wrapped)));
            Ok(m)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    fn status(&self) -> Value {
        let st = self.st.lock().unwrap();
        let m = st.meta.as_ref();
        let get = |k: &str| m.and_then(|m| m.get(k)).cloned().filter(truthy);
        json!({
            "mode": if st.strong() { "strong" } else { "standard" },
            "unlocked": !st.strong() || st.dk.is_some(),
            "skipped": st.skipped,
            "corrupt": st.corrupt(),
            "failures": get("failures").unwrap_or(json!(0)),
            "wipeAfter": get("wipeAfter").unwrap_or(json!(0)),
            "retryAfterMs": (st.num("lockedUntil") - now_ms()).max(0.0) as i64,
            "created": get("created").unwrap_or(Value::Null),
            "kdf": match m {
                Some(m) if !st.corrupt() => json!({"N": m["kdf"]["N"], "r": m["kdf"]["r"], "p": m["kdf"]["p"]}),
                _ => Value::Null,
            },
        })
    }

    fn exclusive(&self) -> VR<Busy<'_>> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(l("ui.613fcd8ad0e9").into());
        }
        Ok(Busy(&self.busy))
    }

    async fn unlock(&self, passphrase: String) -> Value {
        let _b = match self.exclusive() {
            Ok(b) => b,
            Err(e) => return json!({"ok": false, "error": e.0, "__throw": true}),
        };
        let meta = {
            let st = self.st.lock().unwrap();
            if !st.strong() || st.dk.is_some() {
                return json!({"ok": true});
            }
            if st.corrupt() {
                return json!({"ok": false, "error": l("ui.77c10b8d8523"), "corrupt": true});
            }
            let wait = st.num("lockedUntil") - now_ms();
            if wait > 0.0 {
                return json!({"ok": false, "error": l("ui.962ae10a0f92"), "retryAfterMs": wait as i64});
            }
            st.meta.clone().unwrap()
        };
        match Self::unwrap(&meta, passphrase).await {
            Ok(key) => {
                let mut st = self.st.lock().unwrap();
                st.dk = Some(key);
                st.set("failures", json!(0));
                st.set("lockedUntil", json!(0));
                let _ = self.persist(&st);
                json!({"ok": true})
            }
            Err((true, m)) => json!({"ok": false, "error": m, "pepper": true}),
            Err((false, _)) => {
                let mut st = self.st.lock().unwrap();
                let failures = st.num("failures") + 1.0;
                st.set("failures", json!(failures as i64));
                let until = now_ms() + core::delay_for(failures as u64) as f64;
                st.set("lockedUntil", json!(until as i64));
                let limit = st.num("wipeAfter");
                if limit > 0.0 && failures >= limit {
                    drop(st);
                    self.wipe_all();
                    json!({"ok": false, "wiped": true, "error": format!("{}{}{}", l("ui.29fdda792442"), limit as i64, l("ui.0235c8287c6d")), "failures": 0, "retryAfterMs": 0})
                } else {
                    let _ = self.persist(&st);
                    json!({"ok": false, "wiped": false, "error": l("ui.95534eb04258"), "failures": failures as i64, "retryAfterMs": (until - now_ms()).max(0.0) as i64})
                }
            }
        }
    }

    async fn enable(&self, passphrase: String, wipe_after: f64) -> VR<Value> {
        let _b = self.exclusive()?;
        if self.st.lock().unwrap().strong() {
            return Err(l("ui.025eeca1affb").into());
        }
        if !crate::safe_storage::available() {
            return Err(l("ui.cb000ff549ba").into());
        }
        let a = assess(&passphrase);
        if a["ok"] != json!(true) {
            return Err(format!("{}{}", l("ui.6677f38b9ae8"), a["message"].as_str().unwrap_or("")).into());
        }
        // turned off and on again in one run: the same data key, so blobs a module still holds stay readable
        let retired = self.st.lock().unwrap().retired.clone();
        let key = match retired {
            Some(k) => k,
            None => core::random_bytes(32)?,
        };
        let wrapped = Self::wrap_new(passphrase, key.clone()).await?;
        let mut st = self.st.lock().unwrap();
        let mut m = Map::new();
        m.insert("version".into(), json!(1));
        m.insert("mode".into(), json!("strong"));
        m.extend(wrapped);
        m.insert("failures".into(), json!(0));
        m.insert("lockedUntil".into(), json!(0));
        m.insert("wipeAfter".into(), json!(if wipe_after == 10.0 { 10 } else { 0 }));
        m.insert("created".into(), json!(wc::iso_now()));
        st.meta = Some(Value::Object(m));
        st.dk = Some(key);
        st.skipped = false;
        if let Err(e) = self.persist(&st) {
            st.meta = None;
            st.lock_now();
            return Err(e.into());
        }
        st.drop_retired();
        let r = self.migrate(&st, true, false)?;
        Ok(json!({"migrated": r["changed"], "failed": r["failed"]}))
    }

    /// the passphrase check of change / disable / setWipe (returns the data key)
    async fn verify(&self, passphrase: String) -> VR<Vec<u8>> {
        let meta = {
            let st = self.st.lock().unwrap();
            if !st.strong() || st.corrupt() {
                return Err(l("ui.3b8b2a8b4cbe").into());
            }
            if st.dk.is_none() {
                return Err(locked_msg().into());
            }
            let wait = st.num("lockedUntil") - now_ms();
            if wait > 0.0 {
                return Err(VErr(format!("{}{}{}", l("ui.a14e51b270fe"), (wait / 1000.0).ceil() as i64, l("ui.c86ccc080398")), wait));
            }
            st.meta.clone().unwrap()
        };
        match Self::unwrap(&meta, passphrase).await {
            Ok(key) => {
                let mut st = self.st.lock().unwrap();
                st.set("failures", json!(0));
                st.set("lockedUntil", json!(0));
                Ok(key)
            }
            Err((pepper, m)) => {
                let mut st = self.st.lock().unwrap();
                let failures = st.num("failures") + 1.0;
                st.set("failures", json!(failures as i64));
                st.set("lockedUntil", json!((now_ms() + core::delay_for(failures as u64) as f64) as i64));
                let _ = self.persist(&st);
                Err((if pepper { m } else { l("ui.bed17196906e") }).into())
            }
        }
    }
    async fn disable(&self, current: String) -> VR<Value> {
        let _b = self.exclusive()?;
        let mut key = self.verify(current).await?;
        key.fill(0);
        let mut st = self.st.lock().unwrap();
        let m = self.migrate(&st, false, false)?;
        if m["failed"].as_u64().unwrap_or(0) > 0 {
            return Err(l("ui.1fec4e4fa9e9").into());
        }
        let _ = std::fs::remove_file(&self.file);
        st.meta = None;
        st.retired = st.dk.take();
        Ok(json!({"migrated": m["changed"]}))
    }
    async fn change(&self, current: String, next: String) -> VR<Value> {
        let _b = self.exclusive()?;
        let key = self.verify(current).await?;
        let a = assess(&next);
        if a["ok"] != json!(true) {
            return Err(format!("{}{}", l("ui.bd65e838e41e"), a["message"].as_str().unwrap_or("")).into());
        }
        let wrapped = Self::wrap_new(next, key).await?;
        let mut st = self.st.lock().unwrap();
        if let Some(Value::Object(m)) = st.meta.as_mut() {
            m.extend(wrapped);
            m.insert("failures".into(), json!(0));
            m.insert("lockedUntil".into(), json!(0));
        }
        self.persist(&st)?;
        Ok(json!({"changed": true}))
    }
    async fn set_wipe(&self, current: String, wipe_after: f64) -> VR<Value> {
        let _b = self.exclusive()?;
        let mut key = self.verify(current).await?;
        key.fill(0);
        let mut st = self.st.lock().unwrap();
        let w = if wipe_after == 10.0 { 10 } else { 0 };
        st.set("wipeAfter", json!(w));
        self.persist(&st)?;
        Ok(json!({"wipeAfter": w}))
    }
    fn wipe_all(&self) {
        let _ = super::credential_policy::wipe(&self.dir);
        let _ = std::fs::remove_file(&self.file);
        let mut st = self.st.lock().unwrap();
        // what is left sealed is data, not API keys (the trade journal, the phone link): keep it readable when the vault is open
        if st.open_key().is_some() {
            let _ = self.migrate(&st, false, true);
        }
        st.meta = None;
        st.lock_now();
        st.drop_retired();
        st.skipped = false;
    }
    fn finish(&self, quit: bool) {
        if let Some(tx) = self.finish.lock().unwrap().take() {
            let _ = tx.send(quit);
        }
    }
}
struct Busy<'a>(&'a AtomicBool);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn vault() -> &'static Arc<Vault> {
    VAULT.get().expect("vault registered")
}
/// relay-client `vaultWipe` hook and anything else that must wipe the keys
pub fn wipe_all() {
    if let Some(v) = VAULT.get() {
        v.wipe_all();
    }
}
/// will-quit: forget the data key. After a turn-off a module may have written an old vault blob back from memory: convert
/// those before the key is gone.
pub fn lock_now() {
    if let Some(v) = VAULT.get() {
        let mut st = v.st.lock().unwrap();
        if st.retired.is_some() && !st.strong() {
            let _ = v.migrate(&st, false, true);
        }
        st.drop_retired();
        st.lock_now();
    }
}

fn from_unlock(c: &Call) -> bool {
    VAULT.get().is_some_and(|v| *v.win.lock().unwrap() == Some(c.win) && wc::alive(&c.ctx, c.win))
}
/// `/renderer[\\/]index\.html/.test(sender.getURL())`: the main window (harness: window 1).
fn from_app(c: &Call) -> bool {
    !from_unlock(c) && super::sync_common::is_main_window(&c.ctx, c.win)
}

/// vault.cjs `start()`: in strong mode ask for the passphrase BEFORE any module reads a secret. Ok(true) = quit.
pub async fn start(ctx: &Arc<Ctx>, interactive: bool) -> bool {
    let v = vault().clone();
    v.load();
    if !interactive || !v.st.lock().unwrap().strong() {
        return false;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    *v.finish.lock().unwrap() = Some(tx);
    let id = wc::alloc_id();
    let options = json!({
        "width": 500, "height": 640, "minWidth": 420, "minHeight": 560, "resizable": true, "minimizable": true, "maximizable": true, "fullscreenable": false,
        "title": l("ui.6ad49517be8a"), "backgroundColor": "#141414", "autoHideMenuBar": true,
        "icon": ctx.root.join("assets").join("app.ico").to_string_lossy(),
        "webPreferences": {"preload": "vault-preload.cjs", "contextIsolation": true, "nodeIntegration": false, "sandbox": true}
    });
    wc::create(ctx, id, &options, json!({}));
    *v.win.lock().unwrap() = Some(id);
    {
        let v = v.clone();
        wc::once(id, "closed", move |_| {
            *v.win.lock().unwrap() = None;
            v.finish(true);
        });
    }
    if let Err(e) = wc::load(ctx, id, "renderer/vault.html", &[]).await {
        crate::host::log(&format!("vault: unlock window load failed: {e}"));
    }
    wc::show(ctx, id);
    let quit = rx.await.unwrap_or(true);
    if quit {
        if wc::alive(ctx, id) {
            wc::destroy(ctx, id);
        }
        *v.win.lock().unwrap() = None;
    } else if wc::alive(ctx, id) {
        wc::hide(ctx, id);
    }
    quit
}
/// `browser-window-created` of any other window: the hidden unlock window goes 600 ms later.
pub fn other_window_created(ctx: &Arc<Ctx>) {
    let Some(v) = VAULT.get() else { return };
    if v.win.lock().unwrap().is_none() {
        return;
    }
    let (v, ctx) = (v.clone(), ctx.clone());
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        let id = v.win.lock().unwrap().take();
        if let Some(id) = id {
            if wc::alive(&ctx, id) {
                wc::destroy(&ctx, id);
            }
        }
    });
}

fn envelope(r: VR<Value>) -> Value {
    match r {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(VErr(m, retry)) => json!({"ok": false, "error": {"message": m, "retryAfterMs": retry as i64}}),
    }
}
fn p_of(c: &Call) -> Value {
    let p = c.arg(0);
    if truthy(p) { p.clone() } else { json!({}) }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    // sidecar build: vault.cjs still runs in node (it wraps the sidecar's safeStorage and opens the unlock window there)
    if ctx.app.is_some() && !crate::boot::native() {
        return;
    }
    let dir = ctx.user_data.clone();
    let v = Arc::new(Vault { file: dir.join("vault.json"), dir, st: Mutex::new(St::default()), busy: AtomicBool::new(false), win: Mutex::new(None), finish: Mutex::new(None) });
    if VAULT.set(v).is_ok() {
        crate::safe_storage::set_hook(hook_enc, hook_dec);
    }
    vault().load();

    macro_rules! guarded {
        ($c:ident, $who:expr) => {
            if !$who(&$c) {
                return Ok(envelope(Err(l("ui.4cd741898cbd").into())));
            }
        };
    }
    r.handle("vault:status", |_c| async move { Ok(envelope(Ok(vault().status()))) });
    r.handle("vault:assess", |c| async move { Ok(envelope(Ok(assess(&str_or_empty(p_of(&c).get("passphrase")))))) });
    r.handle("vault:inventory", |c| async move {
        guarded!(c, from_app);
        Ok(envelope(Ok(vault().inventory())))
    });
    r.handle("vault:enable", |c| async move {
        guarded!(c, from_app);
        let p = p_of(&c);
        let pass = str_or_empty(p.get("passphrase"));
        Ok(envelope(vault().enable(pass, js_number(p.get("wipeAfter"))).await))
    });
    r.handle("vault:change", |c| async move {
        guarded!(c, from_app);
        let p = p_of(&c);
        Ok(envelope(vault().change(js_str(p.get("current")), str_or_empty(p.get("next"))).await))
    });
    r.handle("vault:disable", |c| async move {
        guarded!(c, from_app);
        let p = p_of(&c);
        Ok(envelope(vault().disable(js_str(p.get("current"))).await))
    });
    r.handle("vault:setWipe", |c| async move {
        guarded!(c, from_app);
        let p = p_of(&c);
        Ok(envelope(vault().set_wipe(js_str(p.get("current")), js_number(p.get("wipeAfter"))).await))
    });
    r.handle("vault:wipeAll", |c| async move {
        guarded!(c, from_app);
        if p_of(&c).get("confirm") != Some(&json!(true)) {
            return Ok(envelope(Err(l("ui.06fe43d1f64a").into())));
        }
        vault().wipe_all();
        Ok(envelope(Ok(json!({"wiped": true}))))
    });
    r.handle("vault:relaunch", |c| async move {
        guarded!(c, from_app);
        if c.ctx.app.is_some() {
            super::background::restart();
        }
        Ok(envelope(Ok(json!({"relaunching": true}))))
    });

    r.handle("vault:unlock", |c| async move {
        if !from_unlock(&c) {
            return Ok(json!({"ok": false, "error": {"message": l("ui.4cd741898cbd")}}));
        }
        let v = vault().clone();
        let r = v.unlock(str_or_empty(p_of(&c).get("passphrase"))).await;
        if r.get("__throw").is_some() {
            // exclusive() threw inside unlock(): the JS invoke rejects
            return Err(json!({"message": r["error"]}));
        }
        if r["ok"] == json!(true) {
            v.finish(false);
            return Ok(json!({"ok": true, "data": v.status()}));
        }
        Ok(json!({"ok": false, "error": {
            "message": r["error"], "retryAfterMs": r.get("retryAfterMs").cloned().unwrap_or(json!(0)),
            "wiped": r.get("wiped").is_some_and(truthy), "corrupt": r.get("corrupt").is_some_and(truthy),
            "pepper": r.get("pepper").is_some_and(truthy), "failures": r.get("failures").cloned().unwrap_or(json!(0))
        }}))
    });
    r.handle("vault:skip", |c| async move {
        if !from_unlock(&c) {
            return Ok(json!({"ok": false}));
        }
        vault().st.lock().unwrap().skipped = true;
        vault().finish(false);
        Ok(json!({"ok": true}))
    });
    r.handle("vault:quit", |c| async move {
        if !from_unlock(&c) {
            return Ok(json!({"ok": false}));
        }
        vault().finish(true);
        Ok(json!({"ok": true}))
    });
    r.handle("vault:reset", |c| async move {
        if !from_unlock(&c) {
            return Ok(json!({"ok": false}));
        }
        vault().wipe_all();
        vault().finish(false);
        Ok(json!({"ok": true}))
    });

    // headless contract harness: run start() (fake windows) and report the unlock window id
    if super::ui_common::harness(ctx) {
        r.handle("__test:vault-start", |c| async move {
            let ctx = c.ctx.clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            tauri::async_runtime::spawn(async move {
                let quit = start(&ctx, true).await;
                let _ = tx.send(quit);
            });
            for _ in 0..100 {
                if let Some(id) = *vault().win.lock().unwrap() {
                    *PENDING.lock().unwrap() = Some(rx);
                    return Ok(json!({"win": id}));
                }
                if !vault().st.lock().unwrap().strong() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Ok(json!({"win": null, "quit": rx.await.unwrap_or(true)}))
        });
        r.handle("__test:vault-started", |_c| async move {
            let rx = PENDING.lock().unwrap().take();
            match rx {
                Some(rx) => Ok(json!({"quit": rx.await.unwrap_or(true)})),
                None => Ok(Value::Null),
            }
        });
        r.handle("__test:vault-close", |c| async move {
            let id = *vault().win.lock().unwrap();
            if let Some(id) = id {
                wc::destroy(&c.ctx, id);
            }
            Ok(json!(id.is_some()))
        });
        r.handle("__test:vault-quit", |_c| async move {
            lock_now();
            Ok(Value::Null)
        });
        r.handle("__test:vault-enc", |c| async move {
            let s = crate::jsutil::js_string(c.arg(0));
            Ok(match crate::safe_storage::encrypt_string(&s) {
                Ok(b) => json!({"ok": true, "b64": b64(&b), "vault": core::is_vault_blob(&b)}),
                Err(e) => json!({"ok": false, "error": e}),
            })
        });
        r.handle("__test:vault-dec", |c| async move {
            Ok(match crate::safe_storage::decrypt_string(&from_b64(c.arg(0).as_str().unwrap_or(""))) {
                Ok(s) => json!({"ok": true, "text": s}),
                Err(e) => json!({"ok": false, "error": e}),
            })
        });
    }
}
static PENDING: Mutex<Option<tokio::sync::oneshot::Receiver<bool>>> = Mutex::new(None);
