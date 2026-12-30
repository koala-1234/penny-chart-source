//! Port of `relay-client.cjs` (class `RelayClient` + `register`): the PC's membership in the Penny relay group of the main
//! phone and the end-to-end encrypted events (RELAY-E2E-FORMAT.md; same bytes as the JS, Android `RelayLink.java` and
//! `tools/relay-peer.mjs`).
//!
//! Channels: `relay:state`, `relay:refresh`, `relay:forget`, `relay:test`, `relay:log`, `relay:logClear` (all
//! `{ok:true,data}` / `{ok:false,error:{message}}`). No events (main.cjs passes no `onChange`).
//! Files in userData: `relay.json` (sealed identity: `enc:`+DPAPI or `plain:`+base64, same JSON text inside),
//! `relay-log.jsonl` (plain transmission log, cut to the last 300 lines above 600 000 bytes), `watch-sync.json`.
//! Timers: poll every 30 s when active, `refresh` every 20 s while pending (re-armed after each run); watch changes are
//! sent 4 s after the last `watch_changed`; `notify_alarm` waits up to 50 x 200 ms for a running job.
//!
//! What other modules call (JS `app.pennyRelay.*` / `app.pennyRelayHandshake`), as `pub async fn` here:
//! `notify_alarm` (background.cjs), `watch_changed` (toss-backend saveWatchlist), `watch_outbox_now`,
//! `apply_watch_authority`, `forget`, `send_wipe`, `relay_info`, `auto_join` (lan-sync), `pc_name_changed` (lan-sync
//! `onPcName`). While those callers are still JS in the sidecar they reach these through the internal channel
//! `__host:relay` [method, arg] (used by `rust-host/hosted/relay-client.cjs`).
//!
//! Calls INTO modules that are still JS (STAGE10-TODO, through the sidecar channel `__relay:hook` that the hosted stand-in
//! registers, or replaced with `set_hook` once ported): `app.pennyLanSync.name` (display name), `app.openalgoVault.vault
//! .wipeAll()`, `app.pennyLanSync.kill()`. Notifications: the sidecar's Electron stand-in has `Notification.isSupported()
//! === false`, so nothing is shown today either; `set_hook` can add them (`notify` op with {title, body, silent}).
//! The main window's `executeJavaScript` = host `wins::eval` on the window whose URL path is `/index.html`.
//!
//! Test seams (only with env `PENNY_S10_TEST=1`): `PENNY_RELAY_BASE` replaces the server URL; channel `__test:relay`
//! sets the clock, random bytes (`sec_common::set_test_random`: ed25519 seed, x25519 key (clamped like OpenSSL), eph
//! keys, nonces are drawn in the JS order), plain sealing, the LAN name, a fake main-window watchlist, records the
//! hooks, and calls every method.
//!
//! Known differences: a `relay.json` that cannot be opened (key vault still locked: the routes register before the
//! passphrase window, or damaged) is tried again by [`reopen`], never deleted, and kept as `relay.json.bad` when the PC is
//! paired anew meanwhile; a `devices` answer that is
//! truthy but not an array is an error here (JS fails later with a TypeError); network errors are "fetch failed" /
//! "The operation was aborted due to timeout" (undici texts), JSON parse errors use `market_common::json_parse_error`.
use super::main_locale::t;
use super::relay_common::*;
use super::sec_common::{b64, gcm_open, gcm_seal, js_number, node_b64_decode, num, random_bytes, stringify};
use crate::ipc::{undef, Ctx, Router};
use crate::jsutil::{js_num, js_string, len16, slice16};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// No public relay is offered: build with `PENNY_RELAY_URL=https://...` to use your own.
pub const BASE: &str = match option_env!("PENNY_RELAY_URL") {
    Some(u) => u,
    None => "https://relay.invalid",
};
type R<T> = Result<T, String>;
pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type Hook = Arc<dyn Fn(String, Value) -> BoxFut<R<Value>> + Send + Sync>;

#[derive(Default)]
struct Client {
    root: PathBuf,
    me: Option<Map<String, Value>>,
    /// relay.json exists but could not be opened (key vault locked): `me` is empty, the file must survive
    sealed: bool,
    devices: Vec<Value>,
    error: String,
    busy: bool,
    received: Vec<Value>,
    removed: bool,
    timer: Option<tauri::async_runtime::JoinHandle<()>>,
    timer_wait: Option<u64>,
    ws: Option<Map<String, Value>>,
    last_watch_hash: String,
    watch_timer: Option<tauri::async_runtime::JoinHandle<()>>,
    applying_watch: bool,
    sending: bool,
}

#[derive(Default)]
struct Test {
    now: Option<f64>,
    plain: bool,
    /// fake main window: Some(watchlist) = open, None = no main window
    watch: Option<Value>,
    log: Vec<Value>,
}

static CL: OnceLock<Mutex<Client>> = OnceLock::new();
static CTX: OnceLock<Arc<Ctx>> = OnceLock::new();
static TEST: Mutex<Option<Test>> = Mutex::new(None);
static LAN_NAME: Mutex<Option<String>> = Mutex::new(None);
static LAN_OWNED: Mutex<bool> = Mutex::new(false);
static HOOK: Mutex<Option<Hook>> = Mutex::new(None);

fn cl() -> MutexGuard<'static, Client> {
    CL.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}
fn test_mode() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| crate::mods::dev_control::ENABLED && std::env::var("PENNY_S10_TEST").as_deref() == Ok("1"))
}
fn with_test<T>(f: impl FnOnce(&mut Test) -> T) -> Option<T> {
    if !test_mode() {
        return None;
    }
    let mut g = TEST.lock().unwrap();
    Some(f(g.get_or_insert_with(Default::default)))
}
fn now() -> f64 {
    with_test(|t| t.now).flatten().unwrap_or_else(super::sec_common::now_ms)
}
fn base() -> String {
    if test_mode() {
        if let Ok(b) = std::env::var("PENNY_RELAY_BASE") {
            if !b.is_empty() {
                return b;
            }
        }
    }
    BASE.into()
}

/// Replace the calls into modules that are still JS (`name`, `vaultWipe`, `lanKill`, `notify`, `eval`). Return Err to
/// fall back to the built-in behaviour.
pub fn set_hook(h: Hook) {
    *HOOK.lock().unwrap() = Some(h);
}

/// lan-sync `onPcName` (3.3.31): the LAN PC name changed (None = no LAN name, use the Windows name). Sends it end-to-end.
pub async fn pc_name_changed(name: Option<String>) -> Value {
    *LAN_OWNED.lock().unwrap() = true;
    *LAN_NAME.lock().unwrap() = name.filter(|s| !s.is_empty());
    profile_changed().await
}

async fn call_hook(op: &str, arg: Value) -> R<Value> {
    if let Some(r) = with_test(|t| {
        t.log.push(json!([op, arg.clone()]));
        match op {
            "eval" => Ok(match &t.watch {
                Some(w) if arg.as_str() == Some("tossDesk.getWatchlist()") => json!({"ok": true, "data": w}),
                Some(_) => json!(true),
                None => return Err("no window".to_string()),
            }),
            _ => Ok(Value::Null),
        }
    }) {
        return r;
    }
    let hook = HOOK.lock().unwrap().clone();
    if let Some(h) = hook {
        if let Ok(v) = h(op.to_string(), arg.clone()).await {
            return Ok(v);
        }
    }
    let Some(ctx) = CTX.get() else { return Err("no host".into()) };
    let Some(app) = ctx.app.as_ref() else { return Err("no host".into()) };
    match op {
        "eval" => {
            use tauri::Manager as _;
            let Some(h) = crate::host::host(app) else { return Err("no host".into()) };
            let label = app
                .webview_windows()
                .into_iter()
                .find(|(_, w)| w.url().map(|u| u.path() == "/index.html" || u.path().ends_with("/renderer/index.html")).unwrap_or(false))
                .map(|(l, _)| l);
            let Some(label) = label else { return Err("no window".into()) };
            let a = json!({"win": crate::wins::win_id(&label), "code": arg});
            match crate::wins::eval(&h, &a).await {
                Ok(Value::String(s)) => Ok(serde_json::from_str::<Value>(&s).map(crate::ipc::unwrap).unwrap_or(Value::Null)),
                Ok(v) => Ok(v),
                Err(e) => Err(e.get("message").map(js_string).unwrap_or_else(|| e.to_string())),
            }
        }
        // STAGE10-TODO(lan-sync, vault): still JS; the hosted stand-in answers these in the sidecar
        "name" | "vaultWipe" | "lanKill" => {
            let Some(h) = crate::host::host(app) else { return Err("no host".into()) };
            if !h.has_sidecar() {
                return Err("no sidecar".into());
            }
            let args = Value::Array(vec![json!({"op": op})]).to_string();
            match h.request("invoke", 0, "__relay:hook", args).await {
                Ok(s) => Ok(serde_json::from_str::<Value>(&s).map(crate::ipc::unwrap).unwrap_or(Value::Null)),
                Err(e) => Err(e.get("message").map(js_string).unwrap_or_default()),
            }
        }
        // the sidecar's Notification.isSupported() is false: nothing was shown before either
        _ => Ok(Value::Null),
    }
}

/// Reads `app.pennyLanSync.name` from the sidecar while lan-sync is JS (not in test mode, not after `pc_name_changed`).
async fn sync_lan_name() {
    if test_mode() || *LAN_OWNED.lock().unwrap() {
        return;
    }
    if let Ok(v) = call_hook("name", Value::Null).await {
        *LAN_NAME.lock().unwrap() = v.as_str().filter(|s| !s.is_empty()).map(String::from);
    }
}

/// `os.hostname()` (libuv: GetHostNameW = the DNS host name).
pub fn hostname() -> String {
    #[cfg(windows)]
    {
        use windows::core::PWSTR;
        use windows::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
        let mut n: u32 = 0;
        unsafe {
            let _ = GetComputerNameExW(ComputerNameDnsHostname, None, &mut n);
            let mut buf = vec![0u16; n as usize + 1];
            if GetComputerNameExW(ComputerNameDnsHostname, Some(PWSTR(buf.as_mut_ptr())), &mut n).is_ok() {
                return String::from_utf16_lossy(&buf[..n as usize]);
            }
        }
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        std::env::var("HOSTNAME").unwrap_or_default()
    }
}

fn display_name() -> String {
    LAN_NAME.lock().unwrap().clone().filter(|s| !s.is_empty()).unwrap_or_else(hostname)
}

// ---------------------------------------------------------------- identity / sealing

fn secure_available() -> bool {
    if with_test(|t| t.plain) == Some(true) {
        return false;
    }
    super::market_common::secure::available()
}
fn seal(text: &str) -> R<String> {
    if secure_available() {
        Ok(format!("enc:{}", super::market_common::secure::encrypt(text)?))
    } else {
        Ok(format!("plain:{}", b64(text.as_bytes())))
    }
}
fn unseal(text: &str) -> R<String> {
    if let Some(rest) = text.strip_prefix("enc:") {
        if !secure_available() {
            return Err("decryptString".into());
        }
        let s = super::market_common::secure::decrypt(rest);
        return if s.is_empty() { Err("decrypt failed".into()) } else { Ok(s) };
    }
    let tail: String = text.chars().skip(6).collect();
    Ok(String::from_utf8_lossy(&node_b64_decode(&tail)).into_owned())
}

fn relay_file(c: &Client) -> PathBuf {
    c.root.join("relay.json")
}
fn log_file(c: &Client) -> PathBuf {
    c.root.join("relay-log.jsonl")
}

fn load(c: &mut Client) {
    let text = std::fs::read(relay_file(c)).ok().map(|b| String::from_utf8_lossy(&b).into_owned()).filter(|t| !t.trim().is_empty());
    c.me = text
        .as_deref()
        .and_then(|b| unseal(b).ok())
        .and_then(|s| penny_core::user_json::parse(&s).ok())
        .and_then(|v| match v {
            Value::Object(o) => Some(o),
            _ => None,
        });
    c.sealed = text.is_some() && c.me.is_none();
}

/// Tries a relay.json again that did not open before, and starts the poll timer when it opens now. boot.rs calls it after
/// the key-vault window (the routes, and with them [`load`], run before it); the channels call it too, for a vault that
/// is opened later.
pub fn reopen() {
    let mut c = cl();
    if c.me.is_none() && c.sealed {
        load(&mut c);
        if c.me.is_some() {
            schedule(&mut c);
        }
    }
}

fn persist(c: &mut Client) -> R<()> {
    let file = relay_file(c);
    let Some(me) = &c.me else {
        if c.sealed {
            return Ok(()); // an identity that could not be opened is not "no identity"
        }
        return match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        };
    };
    let tmp = c.root.join("relay.json.tmp");
    std::fs::write(&tmp, seal(&stringify(&Value::Object(me.clone())))?).map_err(|e| e.to_string())?;
    if c.sealed {
        penny_core::user_json::keep_bad(&file); // paired anew while the old identity was closed
    }
    std::fs::rename(&tmp, &file).map_err(|e| e.to_string())?;
    c.sealed = false;
    Ok(())
}

fn new_identity() -> Map<String, Value> {
    // JS: generateKeyPairSync('ed25519') then ('x25519'); OpenSSL draws 32 bytes for each, x25519 clamped
    let ed: [u8; 32] = random_bytes(32).try_into().unwrap();
    let x = clamp(random_bytes(32).try_into().unwrap());
    let sign_pub = ed25519_public(&ed);
    let enc_pub = x25519_base(&x);
    let device_id = sha256hex(&sign_pub)[..32].to_string();
    let mut sp = ED25519_PKCS8.to_vec();
    sp.extend_from_slice(&ed);
    let mut xp = X25519_PKCS8.to_vec();
    xp.extend_from_slice(&x);
    let mut m = Map::new();
    m.insert("name".into(), json!(format!("PC-{}", device_id[..4].to_uppercase())));
    m.insert("signPub".into(), json!(b64(&sign_pub)));
    m.insert("encPub".into(), json!(b64(&enc_pub)));
    m.insert("deviceId".into(), json!(device_id));
    m.insert("signPriv".into(), json!(b64(&sp)));
    m.insert("encPriv".into(), json!(b64(&xp)));
    m.insert("groupId".into(), json!(""));
    m.insert("status".into(), json!("none"));
    m.insert("cursor".into(), json!(0));
    m
}

fn me_get<'a>(c: &'a Client, k: &str) -> Option<&'a Value> {
    c.me.as_ref().and_then(|m| m.get(k))
}
fn registered(c: &Client) -> bool {
    truthy(me_get(c, "groupId"))
}
fn active(c: &Client) -> bool {
    me_get(c, "status").and_then(|v| v.as_str()) == Some("active")
}

/// `this.sign(msg)` (TypeError texts when there is no identity).
fn sign(c: &Client, msg: &str) -> R<String> {
    let me = c.me.as_ref().ok_or("Cannot read properties of null (reading 'signPriv')")?;
    let der = buffer_from_b64(me.get("signPriv"))?;
    let seed = private_raw(&der, &ED25519_PKCS8)?;
    Ok(b64(&ed25519_sign(&seed, msg.as_bytes())))
}

fn fingerprint(c: &Client) -> String {
    match me_get(c, "signPub") {
        Some(Value::String(s)) => {
            let h = sha256hex(&node_b64_decode(s)).to_uppercase();
            format!("{}-{}-{}", &h[0..4], &h[4..8], &h[8..12])
        }
        _ => String::new(),
    }
}

// ---------------------------------------------------------------- log

fn log(entry: Value) {
    let file = log_file(&cl());
    let mut o = Map::new();
    o.insert("t".into(), num(now()));
    if let Value::Object(e) = entry {
        for (k, v) in e {
            o.insert(k, v);
        }
    }
    let line = stringify(&Value::Object(o)) + "\n";
    let r: std::io::Result<()> = (|| {
        use std::io::Write as _;
        std::fs::OpenOptions::new().create(true).append(true).open(&file)?.write_all(line.as_bytes())?;
        if std::fs::metadata(&file)?.len() > 600000 {
            let text = String::from_utf8_lossy(&std::fs::read(&file)?).into_owned();
            let lines: Vec<&str> = js_trim(&text).split('\n').collect();
            let keep = &lines[lines.len().saturating_sub(300)..];
            std::fs::write(&file, keep.join("\n") + "\n")?;
        }
        Ok(())
    })();
    let _ = r; // logging must never break sending
}

fn log_local(path: &str, error: &str) {
    log(json!({"method": "LOCAL", "path": path, "error": error}));
}

pub fn log_list(limit: usize) -> Value {
    let file = log_file(&cl());
    let Ok(b) = std::fs::read(&file) else { return json!([]) };
    let text = String::from_utf8_lossy(&b).into_owned();
    let lines: Vec<&str> = js_trim(&text).split('\n').collect();
    let mut out = Vec::new();
    for l in lines[lines.len().saturating_sub(limit)..].iter().rev() {
        match serde_json::from_str::<Value>(l) {
            Ok(v) => out.push(v),
            Err(_) => return json!([]),
        }
    }
    Value::Array(out)
}

pub fn log_clear() -> R<()> {
    let file = log_file(&cl());
    match std::fs::remove_file(&file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------- signed requests

/// `this.call(method, pathWithQuery, body, {registered, plain})`
async fn call(method: &str, pq: &str, body: Option<&Value>, registered_req: bool, plain: &str) -> R<Value> {
    let raw = body.map(stringify).unwrap_or_default();
    let ts = js_num(now());
    let nonce = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes(16));
    let msg = ["PENNY-RELAY-v1", method, pq, &ts, &nonce, &sha256hex(raw.as_bytes())].join("\n");
    let (sig, dev) = {
        let c = cl();
        let sig = sign(&c, &msg)?;
        let dev = if registered_req { Some(me_get(&c, "deviceId").map(js_string).unwrap_or_else(|| "undefined".into())) } else { None };
        (sig, dev)
    };
    let url = base() + pq;
    let mut req = penny_core::http::Request { method: method.into(), url, timeout_ms: 20000, ..Default::default() }
        .header("x-timestamp", ts.clone())
        .header("x-nonce", nonce)
        .header("x-signature", sig)
        .header("content-type", "application/json");
    if let Some(d) = dev {
        req = req.header("x-device-id", d);
    }
    if method != "GET" {
        req.body = Some(raw.clone().into_bytes());
    }
    let mut status = 0u16;
    let mut text = String::new();
    let result: R<Value> = async {
        let res = penny_core::http::send(req).await.map_err(|e| {
            if format!("{e:?}").contains("TimedOut") || format!("{e:#}").contains("timed out") {
                "The operation was aborted due to timeout".to_string()
            } else {
                "fetch failed".to_string()
            }
        })?;
        status = res.status;
        text = res.text();
        let j: Value = if text.is_empty() { json!({}) } else { serde_json::from_str(&text).map_err(|_| super::market_common::json_parse_error(&text))? };
        if status == 401 && registered_req && registered(&cl()) {
            let e = prop(Some(&j), "error")?;
            if regex_unknown_device(&js_str(or(e, Some(&json!(""))))) {
                cl().removed = true; // 3.2.100: the main phone removed this PC from the group
            }
        }
        if status >= 400 {
            let e = prop(Some(&j), "error")?;
            return Err(if truthy(e) { js_str(e) } else { format!("HTTP {status}") });
        }
        Ok(j)
    }
    .await;
    let error = result.as_ref().err().cloned().unwrap_or_default();
    log(json!({"method": method, "path": pq, "status": status, "sentBytes": len16(&raw), "body": slice16(&raw, 6000),
        "response": slice16(&text, 2000), "plain": slice16(plain, 4000), "error": error}));
    result
}

fn regex_unknown_device(s: &str) -> bool {
    s.to_lowercase().contains("unknown device")
}

/// `(await call(...)).devices || []`
fn devices_of(j: &Value) -> R<Vec<Value>> {
    let d = prop(Some(j), "devices")?;
    if !truthy(d) {
        return Ok(Vec::new());
    }
    match d {
        Some(Value::Array(a)) => Ok(a.clone()),
        _ => Err("this.devices.find is not a function".into()),
    }
}

// ---------------------------------------------------------------- names / state

fn my_name(c: &Client) -> Value {
    let n = clean(Some(&json!(display_name())), 64);
    if !n.is_empty() {
        return json!(n);
    }
    match &c.me {
        Some(m) => m.get("name").cloned().unwrap_or_else(undef),
        None => json!(""),
    }
}

fn name_of(c: &Client, d: Option<&Value>) -> Value {
    if !truthy(d) {
        return json!("");
    }
    if c.me.is_some() && strict_eq(get(d, "id"), me_get(c, "deviceId")) {
        return my_name(c);
    }
    let names = me_get(c, "names");
    let n = if truthy(names) { get(names, &js_str(get(d, "id"))) } else { None };
    let nn = and_get(n, "name");
    if truthy(nn) {
        return nn.cloned().unwrap();
    }
    let dn = get(d, "name");
    if truthy(dn) {
        return dn.cloned().unwrap();
    }
    json!("")
}

fn named(c: &Client, d: Option<&Value>) -> Value {
    match d {
        Some(Value::Object(o)) => {
            let mut o = o.clone();
            o.insert("name".into(), name_of(c, d));
            Value::Object(o)
        }
        Some(v) if truthy(Some(v)) => v.clone(),
        Some(v) => v.clone(),
        None => undef(),
    }
}

fn opt(v: Option<&Value>) -> Value {
    v.cloned().unwrap_or_else(undef)
}

fn state_of(c: &Client) -> Value {
    let has = c.me.is_some();
    json!({
        "registered": registered(c),
        "status": if has { opt(me_get(c, "status")) } else { json!("none") },
        "name": my_name(c),
        "groupId": if has { opt(me_get(c, "groupId")) } else { json!("") },
        "deviceId": if has { opt(me_get(c, "deviceId")) } else { json!("") },
        "fingerprint": if has { json!(fingerprint(c)) } else { json!("") },
        "devices": c.devices.iter().map(|d| named(c, Some(d))).collect::<Vec<_>>(),
        "error": c.error,
        "busy": c.busy,
    })
}

pub fn state() -> Value {
    state_of(&cl())
}

fn find_device(c: &Client, id: Option<&Value>) -> Option<Value> {
    c.devices.iter().find(|d| strict_eq(get(Some(d), "id"), id)).cloned()
}

/// `applyNames(b, from)`
fn apply_names(c: &mut Client, b: &Value, from: Option<&Value>) -> (u32, u32) {
    let Some(Value::Array(list)) = get(Some(b), "names") else { return (0, 0) };
    if !truthy(from) {
        return (0, 0);
    }
    let me = c.me.get_or_insert_with(Map::new);
    if !me.get("names").is_some_and(|v| v.is_object()) {
        me.insert("names".into(), json!({}));
    }
    let map = me.get_mut("names").and_then(|v| v.as_object_mut()).unwrap();
    let (mut taken, mut dropped) = (0, 0);
    for e in list.iter().take(100) {
        let e = Some(e);
        let device = clean(and_get(e, "device"), 64);
        let name = clean(and_get(e, "name"), 64);
        let ts = and_get(e, "ts").map(js_number).unwrap_or(f64::NAN);
        if device.is_empty() || name.is_empty() || !ts.is_finite() {
            continue;
        }
        if !strict_eq(Some(&json!(device)), get(from, "id")) && !truthy(get(from, "is_main")) {
            dropped += 1;
            continue;
        }
        if let Some(old) = map.get(&device) {
            if truthy(Some(old)) && get(Some(old), "ts").map(js_number).unwrap_or(f64::NAN) >= ts {
                continue;
            }
        }
        map.insert(device, json!({"name": name, "ts": num(ts)}));
        taken += 1;
    }
    (taken, dropped)
}

// ---------------------------------------------------------------- guard + timers

async fn guard<F, Fut>(job: F) -> Value
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = R<()>>,
{
    {
        let mut c = cl();
        if c.busy {
            return state_of(&c);
        }
        c.busy = true;
        c.error.clear();
    }
    if let Err(e) = job().await {
        cl().error = e;
    }
    let removed = {
        let mut c = cl();
        if c.removed {
            // plain removal: the relay identity goes, the PC's own API keys stay (only the kill switch erases them)
            c.removed = false;
            c.me = None;
            c.devices.clear();
            c.received.clear();
            c.error = t("relay.removed", &[]);
            let _ = persist(&mut c);
            if let Some(h) = c.timer.take() {
                h.abort();
            }
            c.timer_wait = None;
            true
        } else {
            false
        }
    };
    if removed {
        log_local("/devices/me", "removed from the group by the main phone");
    }
    let mut c = cl();
    c.busy = false;
    state_of(&c)
}

fn schedule(c: &mut Client) {
    if let Some(h) = c.timer.take() {
        h.abort();
    }
    c.timer_wait = None;
    if !registered(c) {
        return;
    }
    let wait = if active(c) { 30000 } else { 20000 };
    c.timer_wait = Some(wait);
    let task = tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(wait)).await;
        // fired: like a fired setTimeout, a later clearTimeout (schedule() inside the job) must not stop this run
        {
            let mut c = cl();
            c.timer = None;
            c.timer_wait = None;
        }
        sync_lan_name().await;
        let is_active = {
            let c = cl();
            c.me.is_some() && active(&c)
        };
        if is_active {
            poll_events().await;
        } else {
            refresh().await;
        }
        schedule(&mut cl());
    });
    c.timer = Some(task);
}

// ---------------------------------------------------------------- membership

/// `join(groupId, name, expectMain)`
async fn join(group_id: Value, expect_main: Value) -> Value {
    guard(|| async move {
        if registered(&cl()) {
            return Err(t("ui.f235ea56f21c", &[]));
        }
        let g = js_str(or(Some(&group_id), Some(&json!(""))));
        if !group_ok(&g) {
            return Err(t("ui.37a9b0492ed2", &[]));
        }
        let me = new_identity();
        let body = json!({"group_id": group_id, "sign_pub": me["signPub"], "enc_pub": me["encPub"], "kind": "pc", "name": me["name"]});
        cl().me = Some(me);
        match call("POST", "/devices/request", Some(&body), false, "").await {
            Ok(r) => {
                let mut c = cl();
                let st = prop(Some(&r), "status")?;
                let status = if truthy(st) { st.cloned().unwrap() } else { json!("pending") };
                if let Some(me) = c.me.as_mut() {
                    me.insert("groupId".into(), group_id.clone());
                    me.insert("status".into(), status);
                    me.insert("expectMain".into(), json!(clean(Some(&expect_main), 64)));
                }
                persist(&mut c)?;
                schedule(&mut c);
                Ok(())
            }
            Err(e) => {
                cl().me = None;
                Err(e)
            }
        }
    })
    .await
}

fn group_ok(g: &str) -> bool {
    let n = g.chars().count();
    (8..=64).contains(&n) && g.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// `app.pennyRelayHandshake(p)` = `autoJoin(p)` (lan-sync, after the QR pairing).
pub async fn auto_join(p: &Value) -> R<Value> {
    let p = Some(p);
    let group_id = js_str(or(and_get(p, "groupId"), Some(&json!(""))));
    let main = js_str(or(and_get(p, "mainSignPub"), Some(&json!(""))));
    let main_ok = (40..=50).contains(&main.chars().count()) && main.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='));
    if !group_ok(&group_id) || !main_ok {
        return Err(t("ui.e0abdf994faa", &[]));
    }
    reopen();
    {
        let mut c = cl();
        if registered(&c) && !strict_eq(me_get(&c, "groupId"), Some(&json!(group_id))) {
            c.me = None;
            c.devices.clear();
            persist(&mut c)?;
        }
    }
    if !registered(&cl()) {
        let st = join(json!(group_id), json!(main)).await;
        if !registered(&cl()) {
            let e = st.get("error");
            return Err(if truthy(e) { js_str(e) } else { t("ui.cd374eddb703", &[]) });
        }
    }
    let c = cl();
    Ok(json!({"deviceId": opt(me_get(&c, "deviceId")), "signPub": opt(me_get(&c, "signPub")), "encPub": opt(me_get(&c, "encPub")),
        "status": opt(me_get(&c, "status")), "name": opt(me_get(&c, "name"))}))
}

/// `relayInfo()` for a second phone on the LAN.
pub fn relay_info() -> R<Value> {
    let c = cl();
    if !registered(&c) || !active(&c) {
        return Err(t("ui.2563ae795270", &[]));
    }
    let main = c.devices.iter().find(|d| truthy(get(Some(d), "is_main")));
    let em = me_get(&c, "expectMain");
    let sp = and_get(main, "sign_pub");
    let msp = if truthy(em) { em.cloned().unwrap() } else if truthy(sp) { sp.cloned().unwrap() } else { json!("") };
    if !truthy(Some(&msp)) {
        return Err(t("ui.1f3368a2df83", &[]));
    }
    Ok(json!({"groupId": opt(me_get(&c, "groupId")), "mainSignPub": msp}))
}

pub async fn refresh() -> Value {
    guard(|| async {
        if !registered(&cl()) {
            return Ok(());
        }
        let st = call("GET", "/devices/me", None, true, "").await?;
        {
            let mut c = cl();
            let s = prop(Some(&st), "status")?;
            let next = if truthy(s) { s.cloned() } else { me_get(&c, "status").cloned() };
            if let (Some(me), Some(n)) = (c.me.as_mut(), next) {
                me.insert("status".into(), n);
            }
            persist(&mut c)?;
        }
        if active(&cl()) {
            let devs = devices_of(&call("GET", "/devices", None, true, "").await?)?;
            let mut c = cl();
            c.devices = devs;
            let main = c.devices.iter().find(|d| truthy(get(Some(d), "is_main"))).cloned();
            let em = me_get(&c, "expectMain").cloned();
            if truthy(em.as_ref()) && (main.is_none() || !strict_eq(get(main.as_ref(), "sign_pub"), em.as_ref())) {
                c.me = None;
                c.devices.clear();
                persist(&mut c)?;
                return Err(t("ui.f4586f36a0c5", &[]));
            }
        }
        schedule(&mut cl());
        Ok(())
    })
    .await;
    let go = {
        let c = cl();
        c.me.is_some() && active(&c) && c.error.is_empty()
    };
    if go {
        poll_events().await;
    }
    state()
}

pub async fn forget() -> Value {
    guard(|| async {
        let mut c = cl();
        c.me = None;
        c.devices.clear();
        persist(&mut c)?;
        schedule(&mut c);
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------- end-to-end events

/// `encrypt(recipient, type, body)` -> base64 blob
fn encrypt(recipient: &Value, typ: &str, body: &str) -> R<String> {
    let c = cl();
    let to = js_str(get(Some(recipient), "id"));
    let ts = now();
    let from = js_str(me_get(&c, "deviceId"));
    let sig = sign(&c, &["PENNY-EVENT-v1", &from, &to, typ, &js_num(ts), body].join("\n"))?;
    let inner = stringify(&json!({"from": opt(me_get(&c, "deviceId")), "type": typ, "ts": num(ts), "body": body, "sig": sig}));
    let eph: [u8; 32] = clamp(random_bytes(32).try_into().unwrap());
    let eph_pub = x25519_base(&eph);
    let enc = buffer_from_b64(get(Some(recipient), "enc_pub"))?;
    let enc_k = public_raw(&enc)?;
    let shared = x25519_shared(&eph, &enc_k)?;
    let mut salt = eph_pub.to_vec();
    salt.extend_from_slice(&enc);
    let key = hkdf32(&shared, &salt, b"PENNY-EVENT-v1");
    let nonce = random_bytes(12);
    let aad = format!("PENNY-EVENT-v1\n{from}\n{to}\n{typ}");
    let ct = gcm_seal(&key, &nonce, aad.as_bytes(), inner.as_bytes())?;
    let mut blob = vec![1u8];
    blob.extend_from_slice(&eph_pub);
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&ct);
    Ok(b64(&blob))
}

/// `[...].join('\n')` element: undefined/null -> ''
fn join_part(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => js_string(v),
    }
}

fn decrypt(c: &Client, ev: &Value) -> R<Value> {
    let blob = buffer_from_b64(ev.get("ciphertext"))?;
    if blob.first() != Some(&1) || blob.len() < 61 {
        return Err("unknown format".into());
    }
    let (eph, nonce, ct) = (&blob[1..33], &blob[33..45], &blob[45..]);
    let my_enc = buffer_from_b64(me_get(c, "encPub"))?;
    let priv_ = private_raw(&buffer_from_b64(me_get(c, "encPriv"))?, &X25519_PKCS8)?;
    let shared = x25519_shared(&priv_, &public_raw(eph)?)?;
    let mut salt = eph.to_vec();
    salt.extend_from_slice(&my_enc);
    let key = hkdf32(&shared, &salt, b"PENNY-EVENT-v1");
    let me_id = js_str(me_get(c, "deviceId"));
    let aad = format!("PENNY-EVENT-v1\n{}\n{}\n{}", js_str(ev.get("from_device")), me_id, js_str(ev.get("type")));
    let plain = gcm_open(&key, nonce, aad.as_bytes(), ct)?;
    let text = String::from_utf8_lossy(&plain).into_owned();
    let inner: Value = serde_json::from_str(&text).map_err(|_| super::market_common::json_parse_error(&text))?;
    let sender = find_device(c, ev.get("from_device"));
    if sender.is_none() || !strict_eq(prop(Some(&inner), "from")?, ev.get("from_device")) {
        return Err("unknown sender".into());
    }
    let pub_ = public_raw(&buffer_from_b64(get(sender.as_ref(), "sign_pub"))?)?;
    let msg = ["PENNY-EVENT-v1".to_string(), join_part(inner.get("from")), me_id, join_part(ev.get("type")), join_part(inner.get("ts")), join_part(inner.get("body"))].join("\n");
    let sig = buffer_from_b64(inner.get("sig"))?;
    if !ed25519_verify(&pub_, msg.as_bytes(), &sig) {
        return Err("bad signature".into());
    }
    Ok(inner)
}

/// `send(type, body, {kinds:['mobile']})`: to every other active phone of the group.
pub async fn send(typ: &str, body: Value) -> Value {
    let typ = typ.to_string();
    guard(|| async move {
        if !registered(&cl()) || !active(&cl()) {
            return Err(t("ui.7545af545241", &[]));
        }
        let body = match &body {
            Value::String(s) if (typ == "alarm" || typ == "change") && len16(s) <= 40000 => s.clone(),
            _ => return Err(t("ui.0a98834c20f2", &[])),
        };
        let devs = devices_of(&call("GET", "/devices", None, true, "").await?)?;
        cl().devices = devs.clone();
        let mut sent = 0;
        for d in &devs {
            let skip = {
                let c = cl();
                strict_eq(get(Some(d), "id"), me_get(&c, "deviceId"))
                    || get(Some(d), "status").and_then(|v| v.as_str()) != Some("active")
                    || get(Some(d), "kind").and_then(|v| v.as_str()) != Some("mobile")
            };
            if skip {
                continue;
            }
            let ct = encrypt(d, &typ, &body)?;
            let plain = format!("{}{}) {}", t("ui.858ebd630b6e", &[]), js_str(Some(&name_of(&cl(), Some(d)))), body);
            call("POST", "/events", Some(&json!({"to_device": opt(get(Some(d), "id")), "type": typ, "ciphertext": ct})), true, &plain).await?;
            sent += 1;
        }
        if sent == 0 {
            return Err(t("ui.9cff70d5a998", &[]));
        }
        Ok(())
    })
    .await
}

/// `pushProfile()` (inside a guard).
async fn push_profile() -> R<()> {
    let name = clean(Some(&json!(display_name())), 64);
    let (ts, body, devs) = {
        let mut c = cl();
        if name.is_empty() || !registered(&c) || !active(&c) {
            return Ok(());
        }
        let me = c.me.as_mut().unwrap();
        let mut dirty = false;
        if !truthy(me.get("profile")) || !strict_eq(get(me.get("profile"), "name"), Some(&json!(name))) {
            me.insert("profile".into(), json!({"name": name, "ts": num(now())}));
            dirty = true;
        }
        if !me.get("profileSentTo").is_some_and(|v| v.is_object()) {
            me.insert("profileSentTo".into(), json!({}));
        }
        let ts = get(me.get("profile"), "ts").cloned();
        let body = stringify(&json!({"kind": "profile", "names": [{"device": opt(me.get("deviceId")), "name": name, "ts": opt(ts.as_ref())}]}));
        (ts, body, (c.devices.clone(), dirty))
    };
    let (devs, mut dirty) = devs;
    for d in &devs {
        let skip = {
            let c = cl();
            let sent = me_get(&c, "profileSentTo").and_then(|m| m.get(js_str(get(Some(d), "id"))));
            strict_eq(get(Some(d), "id"), me_get(&c, "deviceId")) || get(Some(d), "status").and_then(|v| v.as_str()) != Some("active") || strict_eq(sent, ts.as_ref())
        };
        if skip {
            continue;
        }
        let r: R<()> = async {
            let ct = encrypt(d, "change", &body)?;
            let plain = format!("(profile -> {}) {}", js_str(Some(&name_of(&cl(), Some(d)))), body);
            call("POST", "/events", Some(&json!({"to_device": opt(get(Some(d), "id")), "type": "change", "ciphertext": ct})), true, &plain).await?;
            Ok(())
        }
        .await;
        if r.is_ok() {
            let mut c = cl();
            if let Some(Value::Object(m)) = c.me.as_mut().and_then(|me| me.get_mut("profileSentTo")) {
                m.insert(js_str(get(Some(d), "id")), opt(ts.as_ref()));
            }
            dirty = true;
        }
    }
    if dirty {
        persist(&mut cl())?;
    }
    Ok(())
}

/// `profileChanged()`: the PC display name changed.
pub async fn profile_changed() -> Value {
    {
        let c = cl();
        if !registered(&c) || !active(&c) {
            return state_of(&c);
        }
    }
    guard(|| async {
        let devs = devices_of(&call("GET", "/devices", None, true, "").await?)?;
        cl().devices = devs;
        push_profile().await
    })
    .await
}

// ---------------------------------------------------------------- watchlist sync

fn ws_file(c: &Client) -> PathBuf {
    c.root.join("watch-sync.json")
}

fn ws_load(c: &mut Client) -> &mut Map<String, Value> {
    if c.ws.is_none() {
        let s = penny_core::user_json::read(&ws_file(c));
        if let Some(Value::Object(o)) = s {
            let id = js_str(o.get("id"));
            let id_ok = id.len() == 27 && id.starts_with("pc-") && id[3..].chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
            if strict_eq(o.get("v"), Some(&json!(2))) && id_ok {
                c.ws = Some(o);
            }
        }
        if c.ws.is_none() {
            c.ws = Some(new_pc_sync(&format!("pc-{}", super::sec_common::hex(&random_bytes(12)))));
        }
    }
    let s = c.ws.as_mut().unwrap();
    for k in ["baseline", "pending"] {
        if !truthy(s.get(k)) || !s.get(k).is_some_and(|v| v.is_object() || v.is_array()) {
            s.insert(k.into(), json!({}));
        }
    }
    let seq = js_number(s.get("seq").unwrap_or(&Value::Null));
    s.insert("seq".into(), num(if seq.is_nan() { 0.0 } else { seq }));
    s
}

fn ws_save(c: &Client) {
    let f = ws_file(c);
    let tmp = c.root.join("watch-sync.json.tmp");
    if let Some(s) = &c.ws {
        if std::fs::write(&tmp, stringify(&Value::Object(s.clone()))).is_ok() {
            let _ = std::fs::rename(&tmp, &f);
        }
    }
}

/// `watchOutbox(items)`: changes this PC still has to tell the phone.
pub fn watch_outbox(items: Option<&Value>) -> Value {
    let mut c = cl();
    let s = ws_load(&mut c);
    let save = matches!(items, Some(Value::Array(_))) && pc_local_changed(s, items);
    let out = pc_outbox(s);
    if save {
        ws_save(&c);
    }
    out
}

/// `watchApply(items, msg)`: the phone's list arrived.
pub fn watch_apply(items: Option<&Value>, msg: Option<&Value>) -> R<Value> {
    let mut c = cl();
    let s = ws_load(&mut c);
    let act = pc_apply_authority(s, items, msg)?;
    ws_save(&c);
    Ok(act)
}

/// `watchReset()` (unlink / kill).
pub fn watch_reset() {
    let mut c = cl();
    let s = ws_load(&mut c);
    s.insert("baseline".into(), json!({}));
    s.insert("pending".into(), json!({}));
    s.insert("phone".into(), json!(""));
    ws_save(&c);
    c.last_watch_hash.clear();
}

/// `noteRemoteWatch(items)`
pub fn note_remote_watch(items: &Value) {
    cl().last_watch_hash = sha256hex(stringify(items).as_bytes());
}

/// `watchChanged(items)`: the PC's watchlist was saved (toss-backend). Never fails.
pub fn watch_changed(items: Option<&Value>) {
    if cl().applying_watch {
        return;
    }
    let out = watch_outbox(items);
    let ops = out.get("ops").cloned().unwrap_or(json!([]));
    let mut c = cl();
    if !registered(&c) || !active(&c) || ops.as_array().is_none_or(|a| a.is_empty()) {
        return;
    }
    if sha256hex(stringify(&ops).as_bytes()) == c.last_watch_hash {
        return;
    }
    if let Some(h) = c.watch_timer.take() {
        h.abort();
    }
    let task = tauri::async_runtime::spawn(async {
        tokio::time::sleep(Duration::from_millis(4000)).await;
        cl().watch_timer = None;
        let now_out = watch_outbox(None);
        let ops = now_out.get("ops").cloned().unwrap_or(json!([]));
        if ops.as_array().is_none_or(|a| a.is_empty()) {
            return;
        }
        cl().last_watch_hash = sha256hex(stringify(&ops).as_bytes());
        // send() reports failures in the state, never by throwing: the JS catch is unreachable
        send("change", json!(stringify(&now_out))).await;
    });
    c.watch_timer = Some(task);
}

// ---- register-level glue (main window, notifications, wipe)

fn has_main_window() -> bool {
    if let Some(open) = with_test(|t| t.watch.is_some()) {
        return open;
    }
    let Some(app) = CTX.get().and_then(|c| c.app.clone()) else { return false };
    use tauri::Manager as _;
    app.webview_windows().values().any(|w| w.url().map(|u| u.path() == "/index.html" || u.path().ends_with("/renderer/index.html")).unwrap_or(false))
}

async fn read_watch() -> R<Value> {
    let r = call_hook("eval", json!("tossDesk.getWatchlist()")).await?;
    if !truthy(Some(&r)) || !truthy(get(Some(&r), "ok")) {
        return Err("Watch read failed".into());
    }
    Ok(opt(get(Some(&r), "data")))
}

/// `projectWatch(watch)`: the PC list as sync items.
fn project_watch(watch: &Value) -> R<Value> {
    let items = prop(Some(watch), "items")?;
    let mut out = Vec::new();
    if truthy(items) {
        let Some(Value::Array(a)) = items else { return Err("(watch.items || []).filter is not a function".into()) };
        for i in a {
            if strict_eq(prop(Some(i), "market")?, Some(&json!("MACRO"))) {
                continue;
            }
            let mut o = Map::new();
            if let Some(s) = i.get("symbol") {
                o.insert("symbol".into(), s.clone());
            }
            if let Some(n) = i.get("name") {
                o.insert("name".into(), n.clone());
            }
            let provider = if strict_eq(i.get("market"), Some(&json!("CRYPTO"))) {
                if js_str(i.get("symbol")).starts_with("KRW-") {
                    "upbit"
                } else {
                    "binance"
                }
            } else {
                "pc"
            };
            o.insert("provider".into(), json!(provider));
            o.insert("tags".into(), json!([]));
            out.push(Value::Object(o));
        }
    }
    Ok(Value::Array(out))
}

const AUTH_JS_A: &str = "(async()=>{const act=";
const AUTH_JS_B: &str = r#",r=await tossDesk.getWatchlist();if(!r.ok)throw Error('Watch import failed');const watch=r.data;const key=i=>(i.market==='CRYPTO'?(/^KRW-/.test(i.symbol)?'upbit':'binance'):'pc')+':'+i.symbol;watch.items=watch.items.filter(i=>i.market==='MACRO'||!act.remove.includes(key(i)));for(const n of act.rename)for(const i of watch.items)if(i.market!=='MACRO'&&key(i)===n.provider+':'+n.symbol)i.name=n.name;const tags=await import('./symbol-tags.mjs');for(const item of act.add){if(watch.items.length>=500)break;if(watch.items.some(i=>i.market!=='MACRO'&&key(i)===item.provider+':'+item.symbol))continue;watch.items.push({symbol:item.symbol,name:item.name,label:item.symbol.slice(0,4),color:item.provider==='pc'?'red':'crypto',market:item.provider==='pc'?(/^[0-9]{6}$/.test(item.symbol)?'KR':'US'):'CRYPTO'});for(const tag of item.tags||[])tags.addTag([item.symbol],tag);}const saved=await tossDesk.saveWatchlist(watch);if(!saved.ok)throw Error('Watch save failed');try{await window.desk?.reloadWatch?.();}catch{}return true;})()"#;
const ITEMS_JS_A: &str = "(async()=>{const items=";
const ITEMS_JS_B: &str = r#",r=await tossDesk.getWatchlist();if(!r.ok)throw Error('Watch import failed');const watch=r.data;const tags=await import('./symbol-tags.mjs');let changed=false;for(const item of items){if(!['upbit','binance','pc'].includes(item.provider)||!/^[0-9A-Z.\-]{1,20}$/.test(item.symbol.toUpperCase()))continue;if(!watch.items.some(w=>w.symbol===item.symbol)&&watch.items.length<500){watch.items.push({symbol:item.symbol,name:item.name,label:item.symbol.slice(0,4),color:item.provider==='pc'?'red':'crypto',market:item.provider==='pc'?(/^[0-9]{6}$/.test(item.symbol)?'KR':'US'):'CRYPTO'});changed=true;}for(const tag of item.tags)tags.addTag([item.symbol],tag);}if(changed){const saved=await tossDesk.saveWatchlist(watch);if(!saved.ok)throw Error('Watch save failed');try{await window.desk?.reloadWatch?.();}catch{}}return true;})()"#;

/// `client.applyWatchAuthority(msg)`: the main phone's list (relay or LAN) applied to the PC watchlist.
pub async fn apply_watch_authority(msg: &Value) -> R<()> {
    if !has_main_window() {
        return Err("PC main window is not open".into());
    }
    cl().applying_watch = true;
    let r: R<()> = async {
        let items = project_watch(&read_watch().await?)?;
        let act = watch_apply(Some(&items), Some(msg))?;
        let n = |k: &str| act.get(k).and_then(|v| v.as_array()).map_or(0, |a| a.len());
        if n("add") + n("remove") + n("rename") > 0 {
            call_hook("eval", json!(format!("{AUTH_JS_A}{}{AUTH_JS_B}", stringify(&act)))).await?;
        }
        Ok(())
    }
    .await;
    cl().applying_watch = false;
    r?;
    let items = project_watch(&read_watch().await?)?;
    watch_changed(Some(&items)); // anything still unanswered (or edited meanwhile) goes out again
    Ok(())
}

/// `client.watchOutboxNow()` (lan-sync snapshot).
pub async fn watch_outbox_now() -> R<Value> {
    if has_main_window() {
        let items = project_watch(&read_watch().await?)?;
        Ok(watch_outbox(Some(&items)))
    } else {
        Ok(watch_outbox(None))
    }
}

async fn on_watch(body: &Value, from_main: bool) -> R<()> {
    let b = Some(body);
    if from_main && truthy(b) && strict_eq(get(b, "v"), Some(&json!(2))) && strict_eq(get(b, "from"), Some(&json!("phone"))) {
        return apply_watch_authority(body).await;
    }
    let Some(Value::Array(list)) = get(b, "items").cloned() else { return Ok(()) };
    if !has_main_window() {
        return Ok(());
    }
    let mut items = Vec::new();
    for i in list.iter().take(500) {
        let i = Some(i);
        let empty = json!("");
        let sym = prop(i, "symbol")?;
        let symbol = js_str(or(sym, Some(&empty)));
        let name = js_str(or(or(prop(i, "name")?, sym), Some(&empty)));
        let provider = js_str(or(prop(i, "provider")?, Some(&empty)));
        let tags: Vec<Value> = match prop(i, "tags")? {
            Some(Value::Array(a)) => a.iter().map(|t| json!(slice16(&js_string(t), 40))).take(20).collect(),
            _ => Vec::new(),
        };
        items.push(json!({"symbol": symbol, "name": name, "provider": provider, "tags": tags}));
    }
    let items = Value::Array(items);
    note_remote_watch(&items);
    call_hook("eval", json!(format!("{ITEMS_JS_A}{}{ITEMS_JS_B}", stringify(&items)))).await?;
    Ok(())
}

async fn on_alarm(alarm: &Value, from: &Value) {
    // `alarm.title` on null throws inside the JS try: nothing shown
    if alarm.is_null() {
        return;
    }
    let a = Some(alarm);
    let dflt = json!(t("ui.a3de9e9588c4", &[]));
    let title = clean(if truthy(get(a, "title")) { get(a, "title") } else { Some(&dflt) }, 100);
    let text = if truthy(get(a, "text")) { js_str(get(a, "text")) } else { String::new() };
    let fname = get(Some(from), "name");
    let suffix = if truthy(Some(from)) && truthy(fname) { format!("  · {}", js_str(fname)) } else { String::new() };
    let body = clean(Some(&json!(format!("{text}{suffix}"))), 300);
    let _ = call_hook("notify", json!({"silent": true, "title": title, "body": body})).await;
}

async fn on_wipe(from: &Value) {
    let _ = call_hook("vaultWipe", Value::Null).await;
    let _ = call_hook("lanKill", Value::Null).await;
    watch_reset();
    let name = clean(and_get(Some(from), "name"), 40);
    let _ = call_hook("notify", json!({"title": "Penny Chart", "body": t("relay.wiped", &[("p0", name)])})).await;
}

/// `notifyAlarm(payload)` (background.cjs, every alarm that fires). Never fails.
pub async fn notify_alarm(payload: &Value) -> Value {
    let r: R<Value> = async {
        {
            let c = cl();
            if !registered(&c) || !active(&c) || c.sending {
                return Ok(json!({"delivered": false}));
            }
        }
        for _ in 0..50 {
            if !cl().busy {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let p = Some(payload);
        let title = prop(p, "title")?;
        let title = if truthy(title) { clean(title, 160) } else { clean(Some(&json!(t("ui.df2fd8c0c4e1", &[]))), 160) };
        let message = prop(p, "message")?;
        let price = prop(p, "price")?.map(js_number).unwrap_or(f64::NAN);
        let mut o = Map::new();
        o.insert("title".into(), json!(title));
        let empty = json!("");
        o.insert("text".into(), json!(clean(if truthy(message) { message } else { Some(&empty) }, 500)));
        o.insert("symbol".into(), json!(clean(prop(p, "symbol")?, 30)));
        o.insert("provider".into(), json!(clean(prop(p, "provider")?, 20)));
        o.insert("price".into(), if price.is_finite() { num(price) } else { Value::Null });
        o.insert("interval".into(), json!(clean(prop(p, "interval")?, 8)));
        if strict_eq(prop(p, "interval")?, Some(&json!("flow"))) {
            if let Some(v) = prop(p, "historyId")? {
                o.insert("historyId".into(), v.clone());
            }
            if let Some(v) = prop(p, "flow")? {
                o.insert("flow".into(), v.clone());
            }
            if truthy(prop(p, "name")?) {
                o.insert("name".into(), json!(clean(prop(p, "name")?, 60)));
            }
            if truthy(prop(p, "unusual")?) {
                o.insert("unusual".into(), prop(p, "unusual")?.cloned().unwrap());
            }
            if truthy(prop(p, "quiet")?) {
                o.insert("quiet".into(), json!(true));
            }
        }
        o.insert("direction".into(), json!(clean(prop(p, "direction")?, 10)));
        let time = prop(p, "time")?;
        o.insert("time".into(), if truthy(time) { time.cloned().unwrap() } else { num(now()) });
        let body = stringify(&Value::Object(o));
        cl().sending = true;
        send("alarm", json!(body)).await;
        let e = cl().error.clone();
        Ok(json!({"delivered": e.is_empty(), "error": e}))
    }
    .await;
    cl().sending = false;
    r.unwrap_or_else(|e| json!({"delivered": false, "error": e}))
}

/// `sendWipe()`: kill switch towards the paired phone.
pub async fn send_wipe() -> Value {
    let pending = {
        let c = cl();
        registered(&c) && !active(&c)
    };
    if pending {
        refresh().await;
    }
    {
        let c = cl();
        if !registered(&c) || !active(&c) {
            return json!({"sent": false, "reason": t("ui.fecef8f53e57", &[])});
        }
    }
    let body = stringify(&json!({"kind": "wipe", "from": "pc", "ts": num(now())}));
    let st = send("change", json!(body)).await;
    if truthy(st.get("error")) {
        json!({"sent": false, "reason": st["error"]})
    } else {
        json!({"sent": true})
    }
}

/// `pollEvents()`: fetch, decrypt, apply, acknowledge.
pub async fn poll_events() -> Value {
    guard(|| async {
        if !registered(&cl()) || !active(&cl()) {
            return Ok(());
        }
        let devs = devices_of(&call("GET", "/devices", None, true, "").await?)?;
        cl().devices = devs;
        let mut ids: Vec<Value> = Vec::new();
        let mut cursor_num: Option<f64> = None;
        let cursor: Value = {
            let c = cl();
            let v = me_get(&c, "cursor");
            if truthy(v) {
                v.cloned().unwrap()
            } else {
                json!(0)
            }
        };
        let mut wipe: Option<Value> = None;
        for _round in 0..6 {
            let r = call("GET", &format!("/events?since={}&limit=50", cursor_num.map(js_num).unwrap_or_else(|| js_string(&cursor))), None, true, "").await?;
            let list = prop(Some(&r), "events")?;
            let list: Vec<Value> = match list {
                Some(Value::Array(a)) if truthy(list) => a.clone(),
                _ => Vec::new(),
            };
            if list.is_empty() {
                break;
            }
            for ev in &list {
                let evid = ev.get("id");
                // Math.max(cursor, ev.id): a number from now on, NaN if either is not one
                let (a, b) = (cursor_num.unwrap_or_else(|| js_number(&cursor)), evid.map(js_number).unwrap_or(f64::NAN));
                cursor_num = Some(if a.is_nan() || b.is_nan() { f64::NAN } else { a.max(b) });
                ids.push(opt(evid));
                let dec = decrypt(&cl(), ev);
                let inner = match dec {
                    Ok(i) => i,
                    Err(e) => {
                        log_local(&format!("/events/decrypt#{}", js_str(evid)), &format!("event dropped: {e}"));
                        continue;
                    }
                };
                let got = json!({"id": opt(evid), "from": opt(ev.get("from_device")), "type": opt(ev.get("type")), "ts": opt(inner.get("ts")), "body": opt(inner.get("body"))});
                {
                    let mut c = cl();
                    c.received.push(got);
                    let n = c.received.len();
                    if n > 100 {
                        c.received.drain(..n - 100);
                    }
                }
                let typ = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let body_text = js_str(inner.get("body"));
                if typ == "alarm" {
                    if let Ok(alarm) = serde_json::from_str::<Value>(&body_text) {
                        let from = {
                            let c = cl();
                            let d = find_device(&c, ev.get("from_device"));
                            named(&c, d.as_ref())
                        };
                        on_alarm(&alarm, &from).await;
                    }
                } else if typ == "change" {
                    let r: R<()> = async {
                        let b: Value = serde_json::from_str(&body_text).map_err(|_| super::market_common::json_parse_error(&body_text))?;
                        let kind = prop(Some(&b), "kind")?.cloned();
                        let from = find_device(&cl(), ev.get("from_device"));
                        let main_phone = truthy(get(from.as_ref(), "is_main")) && get(from.as_ref(), "kind").and_then(|v| v.as_str()) == Some("mobile");
                        match kind.as_ref().and_then(|k| k.as_str()) {
                            Some("watch") => on_watch(&b, from.is_some() && main_phone).await?,
                            Some("wipe") => {
                                if from.is_some() && main_phone {
                                    wipe = from;
                                } else {
                                    log_local(&format!("/events/wipe#{}", js_str(evid)), "wipe ignored: sender is not the main phone");
                                }
                            }
                            Some("profile") => {
                                let (_, dropped) = apply_names(&mut cl(), &b, from.as_ref());
                                if dropped > 0 {
                                    log_local(&format!("/events/profile#{}", js_str(evid)), &format!("{dropped} name(s) ignored: only the main device may name other devices"));
                                }
                            }
                            _ => {}
                        }
                        Ok(())
                    }
                    .await;
                    if let Err(e) = r {
                        log_local(&format!("/events/apply#{}", js_str(evid)), &format!("change not applied: {e}"));
                    }
                }
            }
            if !truthy(get(Some(&r), "more")) {
                break;
            }
        }
        if !ids.is_empty() {
            call("POST", "/events/ack", Some(&json!({"ids": ids})), true, "").await?;
            let mut c = cl();
            if let Some(me) = c.me.as_mut() {
                me.insert("cursor".into(), cursor_num.map(num).unwrap_or_else(|| cursor.clone()));
            }
            persist(&mut c)?;
        }
        if wipe.is_none() {
            push_profile().await?;
        }
        if let Some(w) = wipe {
            // 3.2.87: kill switch from the main phone: erase keys, phone links and the relay identity
            let named_w = {
                let c = cl();
                named(&c, Some(&w))
            };
            let nm = clean(Some(&name_of(&cl(), Some(&w))), 64);
            log_local("/events/wipe", &format!("erased by the main phone ({nm})"));
            on_wipe(&named_w).await;
            let r: R<()> = async {
                let body = stringify(&json!({"kind": "wiped", "from": "pc", "ts": num(now())}));
                let ct = encrypt(&w, "change", &body)?;
                call("POST", "/events", Some(&json!({"to_device": opt(w.get("id")), "type": "change", "ciphertext": ct})), true, &format!("(wipe done) {body}")).await?;
                Ok(())
            }
            .await;
            let _ = r;
            let mut c = cl();
            c.me = None;
            c.devices.clear();
            c.received.clear();
            persist(&mut c)?;
            schedule(&mut c);
        }
        Ok(())
    })
    .await
}

/// `relay:test` alarm text: `new Date().toLocaleTimeString('ko-KR')` ("오후 3:04:05", local time zone).
fn ko_time(ms: f64) -> String {
    let Ok(ts) = jiff::Timestamp::from_millisecond(ms as i64) else { return String::new() };
    let z = ts.to_zoned(jiff::tz::TimeZone::system());
    let h = z.hour();
    let h12 = if h % 12 == 0 { 12 } else { h % 12 };
    format!("{} {}:{:02}:{:02}", if h < 12 { "오전" } else { "오후" }, h12, z.minute(), z.second())
}

// ---------------------------------------------------------------- register

fn envelope(r: R<Value>) -> Value {
    match r {
        Ok(v) => json!({"ok": true, "data": v}),
        Err(m) => json!({"ok": false, "error": {"message": m}}),
    }
}

async fn host_call(m: &str, a: &Value) -> R<Value> {
    let some = (!a.is_null() && !crate::ipc::is_undef(a)).then_some(a);
    Ok(match m {
        "notifyAlarm" => notify_alarm(a).await,
        "watchChanged" => {
            watch_changed(some);
            undef()
        }
        "watchOutboxNow" => watch_outbox_now().await?,
        "applyWatchAuthority" => {
            apply_watch_authority(a).await?;
            undef()
        }
        "relayInfo" => relay_info()?,
        "autoJoin" => auto_join(a).await?,
        "sendWipe" => send_wipe().await,
        "forget" => forget().await,
        "watchReset" => {
            watch_reset();
            undef()
        }
        "pcName" => pc_name_changed(a.as_str().map(String::from)).await,
        "profileChanged" => profile_changed().await,
        "state" => state(),
        _ => return Err(format!("unknown relay method {m}")),
    })
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let _ = CTX.set(ctx.clone());
    {
        let mut c = cl();
        c.root = ctx.user_data.clone();
        load(&mut c);
    }
    r.handle("relay:state", |_c| async {
        reopen();
        sync_lan_name().await;
        Ok(envelope(Ok(state())))
    });
    r.handle("relay:refresh", |_c| async {
        reopen();
        sync_lan_name().await;
        Ok(envelope(Ok(refresh().await)))
    });
    r.handle("relay:forget", |_c| async { Ok(envelope(Ok(forget().await))) });
    r.handle("relay:test", |_c| async {
        sync_lan_name().await;
        let body = stringify(&json!({"title": t("ui.8ad4d93053b2", &[]), "text": format!("{}{})", t("ui.cab38a8cd052", &[]), ko_time(now())),
            "test": true, "symbol": "", "provider": "pc", "price": null}));
        send("alarm", json!(body)).await;
        Ok(envelope(Ok(state())))
    });
    r.handle("relay:log", |_c| async { Ok(envelope(Ok(log_list(100)))) });
    // `{ok:true, data:undefined}`: the codec drops an undefined property
    r.handle("relay:logClear", |_c| async {
        Ok(match log_clear() {
            Ok(()) => json!({"ok": true}),
            Err(m) => json!({"ok": false, "error": {"message": m}}),
        })
    });
    // the sidecar's forwarding stand-in (rust-host/hosted/relay-client.cjs) reaches the pub fns here
    r.handle("__host:relay", |c| async move {
        let m = js_string(c.arg(0));
        host_call(&m, c.arg(1)).await.map_err(|e| json!({"message": e}))
    });
    if ctx.app.is_some() {
        tauri::async_runtime::spawn(async {
            sync_lan_name().await;
        });
    }
    schedule(&mut cl());
    if test_mode() {
        r.handle("__test:relay", |c| async move { test_op(c.arg(0).clone(), c.arg(1).clone()).await });
    }
}

// ---------------------------------------------------------------- test channel (PENNY_S10_TEST=1 only)

async fn test_op(op: Value, a: Value) -> Result<Value, Value> {
    let e = |m: String| json!({"message": m});
    let some = |v: &Value| (!v.is_null() && !crate::ipc::is_undef(v)).then(|| v.clone());
    let op = js_string(&op);
    let res: R<Value> = match op.as_str() {
        "setRandom" => {
            super::sec_common::set_test_random(a.as_str().map(super::sec_common::node_hex_decode));
            Ok(Value::Null)
        }
        "setNow" => {
            with_test(|t| t.now = a.as_f64());
            Ok(Value::Null)
        }
        "setPlain" => {
            with_test(|t| t.plain = a.as_bool().unwrap_or(false));
            Ok(Value::Null)
        }
        "setLanName" => {
            *LAN_NAME.lock().unwrap() = a.as_str().map(String::from);
            Ok(Value::Null)
        }
        "setWatch" => {
            with_test(|t| t.watch = some(&a));
            Ok(Value::Null)
        }
        "hooks" => Ok(with_test(|t| Value::Array(std::mem::take(&mut t.log))).unwrap_or_default()),
        "reload" => {
            let mut c = cl();
            load(&mut c);
            c.ws = None;
            Ok(Value::Null)
        }
        "timer" => {
            let c = cl();
            Ok(json!({"poll": c.timer_wait, "watch": c.watch_timer.is_some()}))
        }
        "lastWatchHash" => Ok(json!(cl().last_watch_hash)),
        "received" => Ok(Value::Array(cl().received.clone())),
        "state" => Ok(state()),
        "refresh" => Ok(refresh().await),
        "forget" => Ok(forget().await),
        "pollEvents" => Ok(poll_events().await),
        "profileChanged" => Ok(profile_changed().await),
        "autoJoin" => auto_join(&a).await,
        "relayInfo" => relay_info(),
        "send" => Ok(send(&js_string(&a[0]), a[1].clone()).await),
        "sendWipe" => Ok(send_wipe().await),
        "notifyAlarm" => Ok(notify_alarm(&a).await),
        "watchChanged" => {
            watch_changed(some(&a).as_ref());
            Ok(Value::Null)
        }
        "watchOutbox" => Ok(watch_outbox(some(&a).as_ref())),
        "watchApply" => watch_apply(some(&a[0]).as_ref(), some(&a[1]).as_ref()),
        "watchReset" => {
            watch_reset();
            Ok(Value::Null)
        }
        "noteRemoteWatch" => {
            note_remote_watch(&a);
            Ok(Value::Null)
        }
        "watchOutboxNow" => watch_outbox_now().await,
        "applyWatchAuthority" => apply_watch_authority(&a).await.map(|_| Value::Null),
        "koTime" => Ok(json!(ko_time(js_number(&a)))),
        "x25519" => {
            let k: [u8; 32] = super::sec_common::node_hex_decode(&js_string(&a[0])).try_into().map_err(|_| "len".to_string()).map_err(e)?;
            let u: [u8; 32] = super::sec_common::node_hex_decode(&js_string(&a[1])).try_into().map_err(|_| "len".to_string()).map_err(e)?;
            Ok(json!(super::sec_common::hex(&x25519(&k, &u))))
        }
        _ => Err(format!("unknown op {op}")),
    };
    res.map_err(e)
}
