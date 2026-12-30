//! Port of `updater.cjs` (signed GitHub-release updates). Channels `update:state|check|download|install|apply|skip|auto`
//! (`{ok:true,data}` / `{ok:false,error:{message}}`), event `update:state` (whole state, every window), file
//! `update-prefs.json` (`{"auto":..,"skippedVersion":..}`), installer in `%TEMP%\PennyChartRustUpdate`.
//!
//! On since 4.0.3: the same signed release channel as the Electron editions (`update-config.json`), only in an installed app.
//! The contract test uses `PENNY_UPDATE_BASE` / `PENNY_UPDATE_PUBKEY` (honoured with `PENNY_S10_TEST=1` in a non-installed
//! build; JS: `!app.isPackaged`), and `PENNY_UPDATE_DRYRUN=1` makes install return the command instead of starting it.
//!
//! Known differences: the installer is downloaded in one buffered request (JS streams it and publishes `{received}` every
//! 250 ms; here one progress publish after the body arrived). The stall timer (45 s without data) is a 10 min total
//! timeout. Network failures are "fetch failed". Ed25519 keys are accepted only as the 44-byte SPKI DER form (JS
//! `createPublicKey` also parses other key types and then refuses them: same result).
use super::main_locale::l;
use crate::ipc::{Ctx, Router};
use crate::jsutil::{js_string, slice16};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha512};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const MAX_BYTES: u64 = 600 * 1024 * 1024;
const MAX_MANIFEST: usize = 64 * 1024;
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const SPKI_ED25519: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];

fn file_re() -> &'static regex::Regex {
    static R: OnceLock<regex::Regex> = OnceLock::new();
    R.get_or_init(|| regex::Regex::new(r"^Penny-Chart-(?:Setup|Private-Test|Beta)-(\d+\.\d+\.\d+)-x64\.exe$").unwrap())
}
fn name_ok(s: &str) -> bool {
    static R: OnceLock<regex::Regex> = OnceLock::new();
    R.get_or_init(|| regex::Regex::new(r"^[A-Za-z0-9_.-]{1,100}$").unwrap()).is_match(s)
}
pub fn parse_ver(v: &str) -> Option<[u64; 3]> {
    static R: OnceLock<regex::Regex> = OnceLock::new();
    let c = R.get_or_init(|| regex::Regex::new(r"^(\d+)\.(\d+)\.(\d+)$").unwrap()).captures(v)?;
    // Number('99999999999999999999') is a float in JS; compare as f64-ish: parse saturating
    let n = |i: usize| c[i].parse::<u64>().unwrap_or(u64::MAX);
    Some([n(1), n(2), n(3)])
}
/// `newer(a, b)`: a > b
pub fn newer(a: &str, b: &str) -> bool {
    match (parse_ver(a), parse_ver(b)) {
        (Some(x), Some(y)) => x > y,
        _ => false,
    }
}
/// `verifySignature(bytes, sig, publicKeyB64)`
pub fn verify_signature(bytes: &[u8], sig: &[u8], public_key_b64: &str) -> bool {
    use base64::Engine as _;
    let Ok(der) = base64::engine::general_purpose::STANDARD.decode(public_key_b64.trim()) else { return false };
    if der.len() != 44 || der[..12] != SPKI_ED25519 {
        return false;
    }
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &der[12..]).verify(bytes, sig).is_ok()
}
fn str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) if s.is_empty() => String::new(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(v) => js_string(v),
    }
}
/// `validateManifest(m)`
pub fn validate_manifest(m: &Value) -> Result<Value, String> {
    let Some(o) = m.as_object() else { return Err(l("ui.5d77c9409000")) };
    if o.get("format").and_then(Value::as_str) != Some("penny-update/1") {
        return Err(l("ui.5d77c9409000"));
    }
    let version = o.get("version").and_then(Value::as_str).filter(|v| parse_ver(v).is_some());
    // JS parseVer(String(v)): a number is never x.y.z
    let Some(version) = version else { return Err(l("ui.4b5341152f24")) };
    let file = str_or_empty(o.get("file"));
    match file_re().captures(&file) {
        Some(c) if &c[1] == version => {}
        _ => return Err(l("ui.df7851355c0b")),
    }
    let sha = o.get("sha512").map(|v| str_or_empty(Some(v))).unwrap_or_default();
    if sha.len() != 128 || !sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(l("ui.08f48ffb697e"));
    }
    let size = o.get("size").and_then(Value::as_f64).filter(|f| f.fract() == 0.0 && *f >= 1048576.0 && *f <= MAX_BYTES as f64);
    let Some(size) = size else { return Err(l("ui.d68b4362efe0")) };
    Ok(json!({"version": version, "file": file, "sha512": sha, "size": size as u64,
        "date": slice16(&str_or_empty(o.get("date")), 32), "notes": slice16(&str_or_empty(o.get("notes")), 4000)}))
}

struct Up {
    ctx: Arc<Ctx>,
    base: String,
    test_base: bool,
    public_key: String,
    configured: bool,
    enabled: bool,
    prefs_file: PathBuf,
    dir: PathBuf,
    st: Mutex<Inner>,
    busy: AtomicBool,
    abort: tokio::sync::Notify,
}
struct Inner {
    state: Map<String, Value>,
    manifest: Option<Value>,
    ready: Option<PathBuf>,
    auto: bool,
    skipped: String,
    timer: Option<tauri::async_runtime::JoinHandle<()>>,
}
static UP: OnceLock<Arc<Up>> = OnceLock::new();

impl Up {
    fn state(&self) -> Value {
        Value::Object(self.st.lock().unwrap().state.clone())
    }
    fn status(&self) -> String {
        self.st.lock().unwrap().state.get("status").and_then(Value::as_str).unwrap_or("").to_string()
    }
    fn publish(&self, patch: Value) {
        let s = {
            let mut g = self.st.lock().unwrap();
            if let Value::Object(p) = patch {
                for (k, v) in p {
                    g.state.insert(k, v);
                }
            }
            Value::Object(g.state.clone())
        };
        self.ctx.emit_all("update:state", vec![s]);
    }
    fn persist(&self) -> Result<(), String> {
        let (auto, skipped) = {
            let g = self.st.lock().unwrap();
            (g.auto, g.skipped.clone())
        };
        std::fs::write(&self.prefs_file, json!({"auto": auto, "skippedVersion": skipped}).to_string()).map_err(|e| e.to_string())
    }
    fn host_ok(&self, url: &str) -> bool {
        if self.test_base {
            return true;
        }
        url::Url::parse(url).ok().is_some_and(|u| {
            u.scheme() == "https" && u.host_str().is_some_and(|h| h == "github.com" || h == "githubusercontent.com" || h.ends_with(".githubusercontent.com"))
        })
    }
    async fn get(&self, url: &str, limit: usize) -> Result<Vec<u8>, String> {
        let req = penny_core::http::Request::get(url).header("User-Agent", format!("PennyChart/{}", self.ctx.version)).timeout(20000);
        let res = penny_core::http::send(req).await.map_err(|e| {
            if format!("{e:?}").contains("timed out") || format!("{e:?}").contains("Timeout") {
                l("ui.927276ea9fc7")
            } else {
                "fetch failed".to_string()
            }
        })?;
        if !self.host_ok(&res.url) {
            return Err(l("ui.2f667c22cf93"));
        }
        if !res.ok() {
            return Err(if res.status == 404 { l("ui.41209871591b") } else { format!("{}{}", l("ui.9f0734e2db64"), res.status) });
        }
        if res.body.len() > limit {
            return Err(l("ui.513332b4dae6"));
        }
        Ok(res.body)
    }

    async fn check(self: &Arc<Self>, manual: bool) -> Value {
        if !self.enabled {
            if manual {
                self.publish(json!({"error": if self.configured { l("ui.28454ad77379") } else { l("ui.52fe4e3f0d32") }}));
            }
            return self.state();
        }
        let st = self.status();
        if self.busy.load(Ordering::SeqCst) || st == "downloading" || st == "ready" {
            return self.state();
        }
        self.busy.store(true, Ordering::SeqCst);
        self.publish(json!({"status": "checking", "error": ""}));
        let r: Result<(), String> = async {
            let raw = self.get(&format!("{}/latest.json", self.base), MAX_MANIFEST).await?;
            let sig = self.get(&format!("{}/latest.json.sig", self.base), 1024).await?;
            if !verify_signature(&raw, &sig, &self.public_key) {
                return Err(l("ui.01a63f5089fa"));
            }
            let parsed: Value = serde_json::from_slice(&raw).map_err(|_| super::market_common::json_parse_error(&String::from_utf8_lossy(&raw)))?;
            let m = validate_manifest(&parsed)?;
            let ver = m["version"].as_str().unwrap_or("").to_string();
            self.st.lock().unwrap().manifest = Some(m.clone());
            if !newer(&ver, &self.ctx.version) {
                self.publish(json!({"status": "uptodate", "version": ver, "checkedAt": now()}));
                return Ok(());
            }
            let skipped = self.st.lock().unwrap().skipped.clone();
            let status = if !manual && skipped == ver { "skipped" } else { "available" };
            self.publish(json!({"status": status, "manual": manual, "version": ver, "notes": m["notes"], "size": m["size"], "date": m["date"],
                "file": m["file"], "received": 0, "checkedAt": now()}));
            Ok(())
        }
        .await;
        if let Err(e) = r {
            let cur = self.status();
            let status = if manual { "error".to_string() } else if cur == "checking" { "idle".to_string() } else { cur };
            self.publish(json!({"status": status, "error": e, "checkedAt": now()}));
        }
        self.busy.store(false, Ordering::SeqCst);
        self.state()
    }

    async fn download(self: &Arc<Self>) -> Result<Value, String> {
        let m = {
            let g = self.st.lock().unwrap();
            match (&g.manifest, g.state.get("status").and_then(Value::as_str)) {
                (Some(m), Some("available")) => m.clone(),
                _ => return Err(l("ui.d62e366a0f5b")),
            }
        };
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let file = m["file"].as_str().unwrap_or("").to_string();
        let size = m["size"].as_u64().unwrap_or(0);
        let fin = self.dir.join(&file);
        let part = PathBuf::from(format!("{}.part", fin.to_string_lossy()));
        self.publish(json!({"status": "downloading", "received": 0, "error": ""}));
        let get = async {
            let req = penny_core::http::Request::get(format!("{}/{}", self.base, file))
                .header("User-Agent", format!("PennyChart/{}", self.ctx.version))
                .timeout(600_000);
            let (mut hash, mut received, mut last) = (Sha512::new(), 0u64, std::time::Instant::now());
            penny_core::http::send_to_file::<Fail>(
                req,
                &part,
                |res| {
                    if !self.host_ok(&res.url) {
                        return Err(Fail(l("ui.2f667c22cf93")));
                    }
                    if !res.ok() {
                        return Err(Fail(format!("{}{}).", l("ui.2e8c3105c992"), res.status)));
                    }
                    Ok(())
                },
                |piece, n| {
                    if n > size {
                        return Err(Fail(l("ui.e3b3e9f569f1")));
                    }
                    hash.update(piece);
                    received = n;
                    if last.elapsed() > Duration::from_millis(250) {
                        last = std::time::Instant::now();
                        self.publish(json!({"received": n}));
                    }
                    Ok(())
                },
            )
            .await?;
            if received != size {
                return Err(Fail(format!("{}{} / {}).", l("ui.1ff78acb2989"), received, size)));
            }
            let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
            if Some(hex.as_str()) != m["sha512"].as_str() {
                return Err(Fail(l("ui.4c5709710775")));
            }
            std::fs::rename(&part, &fin).map_err(|e| Fail(e.to_string()))?;
            Ok(received)
        };
        let r: Result<u64, Fail> = tokio::select! {
            r = get => r,
            _ = self.abort.notified() => Err(Fail(l("ui.53dc7c810a47"))),
        };
        match r {
            Ok(received) => {
                self.st.lock().unwrap().ready = Some(fin);
                self.publish(json!({"status": "ready", "received": received}));
                Ok(self.state())
            }
            Err(Fail(e)) => {
                let _ = std::fs::remove_file(&part);
                self.publish(json!({"status": "available", "received": 0, "error": e}));
                Err(e)
            }
        }
    }

    async fn install(self: &Arc<Self>) -> Result<Value, String> {
        let (ready, manifest) = {
            let g = self.st.lock().unwrap();
            if g.state.get("status").and_then(Value::as_str) != Some("ready") || g.ready.is_none() || g.manifest.is_none() {
                return Err(l("ui.be929ad80e30"));
            }
            (g.ready.clone().unwrap(), g.manifest.clone().unwrap())
        };
        let base_ok = ready.file_name().and_then(|n| n.to_str()).is_some_and(|n| file_re().is_match(n));
        if ready.parent() != Some(self.dir.as_path()) || !base_ok {
            return Err(l("ui.ed5ee759a939"));
        }
        let hex = sha512_file(&ready).unwrap_or_default();
        if Some(hex.as_str()) != manifest["sha512"].as_str() {
            let _ = std::fs::remove_file(&ready);
            self.st.lock().unwrap().ready = None;
            self.publish(json!({"status": "available", "error": l("ui.d39f3c2d5c5d")}));
            return Err(l("ui.a7e46eb6f327"));
        }
        let args = ["/S", "--updated", "--force-run"];
        let packaged = crate::host::is_packaged();
        if std::env::var("PENNY_UPDATE_DRYRUN").as_deref() == Ok("1") && !packaged {
            return Ok(json!({"dryRun": true, "command": ready.to_string_lossy(), "args": args}));
        }
        if !packaged {
            return Err(l("ui.ec5ab35be54e"));
        }
        // the installer closes this app, replaces it and starts the new version (--updated --force-run)
        std::process::Command::new(&ready).args(args).spawn().map_err(|e| e.to_string())?;
        tauri::async_runtime::spawn(async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            super::background::quit();
        });
        Ok(json!({"installing": true}))
    }

    fn skip(&self) -> Result<Value, String> {
        let (st, ver) = {
            let g = self.st.lock().unwrap();
            (g.state.get("status").and_then(Value::as_str).unwrap_or("").to_string(), g.state.get("version").and_then(Value::as_str).unwrap_or("").to_string())
        };
        if !(st == "available" || st == "ready") || parse_ver(&ver).is_none() {
            return Err("No update is available to skip.".into());
        }
        let previous = std::mem::replace(&mut self.st.lock().unwrap().skipped, ver.clone());
        if let Err(e) = self.persist() {
            self.st.lock().unwrap().skipped = previous;
            return Err(e);
        }
        self.st.lock().unwrap().ready = None;
        self.publish(json!({"status": "skipped", "skippedVersion": ver, "error": ""}));
        Ok(self.state())
    }

    fn schedule(self: &Arc<Self>) {
        let mut g = self.st.lock().unwrap();
        if let Some(t) = g.timer.take() {
            t.abort();
        }
        if self.enabled && g.auto {
            let me = self.clone();
            g.timer = Some(tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(CHECK_EVERY).await;
                    me.check(false).await;
                }
            }));
        }
    }
}

/// Message of a failed download; a network error reads as in the JS edition.
struct Fail(String);
impl From<penny_core::http::Error> for Fail {
    fn from(e: penny_core::http::Error) -> Self {
        let t = format!("{e:?}");
        Fail(if t.contains("timed out") || t.contains("Timeout") { l("ui.53dc7c810a47") } else { "fetch failed".into() })
    }
}

fn sha512_file(p: &Path) -> std::io::Result<String> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha512::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}
fn now() -> Value {
    json!(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0))
}

/// `app.on('will-quit')`: stop the timer and a running download.
pub fn will_quit() {
    if let Some(u) = UP.get() {
        if let Some(t) = u.st.lock().unwrap().timer.take() {
            t.abort();
        }
        u.abort.notify_waiters();
    }
}
/// `register(...).state()` for other modules.
pub fn state() -> Value {
    UP.get().map(|u| u.state()).unwrap_or(Value::Null)
}

fn wrap(r: Result<Value, String>) -> Result<Value, Value> {
    Ok(match r {
        Ok(v) => json!({"ok": true, "data": v}),
        Err(e) => json!({"ok": false, "error": {"message": e}}),
    })
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let cfg: Value = std::fs::read_to_string(ctx.root.join("update-config.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    let field = |k: &str| match cfg.get(k) {
        Some(v) if !v.is_null() => str_or_empty(Some(v)),
        _ => String::new(),
    };
    let (owner, repo, cfg_key) = (field("owner"), field("repo"), field("publicKey"));
    let dev = crate::mods::dev_control::ENABLED && std::env::var("PENNY_S10_TEST").as_deref() == Ok("1") && !crate::host::is_packaged();
    let env = |k: &str| if dev { std::env::var(k).ok().filter(|s| !s.is_empty()) } else { None };
    let test_base = env("PENNY_UPDATE_BASE");
    let public_key = env("PENNY_UPDATE_PUBKEY").unwrap_or(cfg_key);
    let configured = (test_base.is_some() || (name_ok(&owner) && name_ok(&repo))) && !public_key.is_empty();
    let enabled = configured && (test_base.is_some() || crate::host::is_packaged());
    let base = test_base.clone().unwrap_or_else(|| format!("https://github.com/{owner}/{repo}/releases/latest/download"));
    let prefs_file = ctx.user_data.join("update-prefs.json");
    let (mut auto, mut skipped) = (true, String::new());
    if let Some(p) = std::fs::read_to_string(&prefs_file).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
        auto = p.get("auto") != Some(&Value::Bool(false));
        skipped = p.get("skippedVersion").and_then(Value::as_str).filter(|v| parse_ver(v).is_some()).unwrap_or("").to_string();
    }
    let mut state = Map::new();
    for (k, v) in [
        ("status", json!(if enabled { "idle" } else { "disabled" })),
        ("current", json!(ctx.version)),
        ("configured", json!(configured)),
        ("enabled", json!(enabled)),
        ("auto", json!(auto)),
        ("skippedVersion", json!(skipped)),
        ("version", json!("")),
        ("notes", json!("")),
        ("size", json!(0)),
        ("received", json!(0)),
        ("date", json!("")),
        ("error", json!("")),
        ("checkedAt", json!(0)),
        ("file", json!("")),
    ] {
        state.insert(k.into(), v);
    }
    let up = Arc::new(Up {
        ctx: ctx.clone(),
        base,
        test_base: test_base.is_some(),
        public_key,
        configured,
        enabled,
        prefs_file,
        dir: std::env::temp_dir().join("PennyChartRustUpdate"),
        st: Mutex::new(Inner { state, manifest: None, ready: None, auto, skipped, timer: None }),
        busy: AtomicBool::new(false),
        abort: tokio::sync::Notify::new(),
    });
    let _ = UP.set(up.clone());
    let u = || UP.get().unwrap().clone();

    r.handle("update:state", move |_c| async move { wrap(Ok(u().state())) });
    r.handle("update:check", move |_c| async move { wrap(Ok(u().check(true).await)) });
    r.handle("update:download", move |_c| async move { wrap(u().download().await) });
    r.handle("update:install", move |_c| async move { wrap(u().install().await) });
    r.handle("update:apply", move |_c| async move {
        let up = u();
        if up.status() == "available" {
            if let Err(e) = up.download().await {
                return wrap(Err(e));
            }
        }
        wrap(up.install().await)
    });
    r.handle("update:skip", move |_c| async move { wrap(u().skip()) });
    r.handle("update:auto", move |c| async move {
        let up = u();
        let on = c.arg(0).as_object().and_then(|o| o.get("on")).filter(|v| !crate::ipc::is_undef(v)).cloned();
        let previous = up.st.lock().unwrap().auto;
        let next = on != Some(Value::Bool(false));
        up.st.lock().unwrap().auto = next;
        if let Err(e) = up.persist() {
            up.st.lock().unwrap().auto = previous;
            return wrap(Err(e));
        }
        up.publish(json!({"auto": next}));
        up.schedule();
        if next && up.enabled {
            let u2 = up.clone();
            tauri::async_runtime::spawn(async move {
                u2.check(false).await;
            });
        }
        wrap(Ok(up.state()))
    });

    if up.enabled {
        if up.st.lock().unwrap().auto {
            let u2 = up.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_secs(6)).await;
                u2.check(false).await;
            });
        }
        up.schedule();
    }
}
