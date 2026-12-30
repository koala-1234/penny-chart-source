//! Port of `broker-backend.cjs` (`registerBrokers`): the 16 broker IPC channels — broker:list / save / test / candles /
//! flow / history / subscribe / portal, free:get / set, account:aggregate / broker, brokerOrder:accounts / open / place /
//! cancel — the engines (BrokerEngine kis·kiwoom·ls·kb, Meritz, Daishin bridge, FreeEngine), `broker-settings.json`
//! (keys / account / token encrypted with safeStorage = DPAPI), the trading audit log, and the `stream:event` events to
//! the windows that subscribed. Every channel answers `{ok:true,data}` / `{ok:false,error:{message}}` with the message
//! redacted by every engine, like the JS `handle()` wrapper.
//!
//! Orders: `brokerOrder:place` / `brokerOrder:cancel` fail with "error" as in JS since 3.3.40 (broker_orders.rs).
//!
//! Exports (returned object of registerBrokers): `account_snapshot()`, `executions(opts)`; `attach_window` /
//! `window_closed(win)` (attachBrokerWindow), `shutdown()` (app 'will-quit'), `set_hooks(Hooks)` (app.penny* /
//! tossAccounts / confirm / security lock; filled from toss_backend + security in the app by `register`),
//! `set_journal(JournalFns)` (trade-journal normalize/hash for executions; set from trade_journal.rs in the app).
//! In the app, `register` also hands `executions` to `trade_journal_ipc::set_broker_executions`.
//! Internal channels for the sidecar stand-in `rust-host/hosted/broker-backend.cjs`: `__broker:account-snapshot`,
//! `__broker:executions`, `__broker:closed`, `__broker:others`.
//! Test channels (`PENNY_S10_TEST=1` and no app): `__test:broker:*` (see the bottom of this file).
//!
//! Differences:
//! - events go to every window that subscribed (JS: to subscribed windows that were also attached with
//!   attachBrokerWindow; every broker window is attached, so the receivers are the same).
//! - `delegate.engine(id)` of the free engine gives no engine for an unknown id (the JS threw check()'s message; the
//!   free engine then reports its own "no engine" text). Not reachable: free.kr is validated on save.
//! - the dev-only `verify-brokers.cjs` options (fake fetcher / websocket / daishin) are not taken; tests use
//!   `PENNY_BROKER_TEST_PROXY` instead.
//! - texts of PROVIDERS / OTHER_PROVIDERS follow the current language (JS: language at start-up).
use super::broker_accounts as accts;
use super::broker_common::{self as bc, or, s, truthy, BoxFut, StreamFn};
use super::broker_engine::{self as be, AnyEngine, BrokerEngine, R};
use super::broker_executions::{self as bx, JournalFns};
use super::broker_orders::{self as bo, OrderService};
use super::daishin_engine::DaishinEngine;
use super::free_engine::{self as fe, FreeEngine};
use super::main_locale::l;
use crate::ipc::{Ctx, Router};
use futures_util::future::{FutureExt as _, Shared};
use penny_core::app_preferences::jsjson as js;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

type SharedR = Shared<BoxFut<R<Value>>>;
const FREE_KR: [&str; 7] = ["penny", "kis", "kiwoom", "ls", "meritz", "daishin", "kb"];
const FREE_US: [&str; 2] = ["penny", "alpaca"];
const ACCOUNT_IDS: [&str; 5] = ["kis", "kiwoom", "ls", "meritz", "daishin"];

/// `OTHER_PROVIDERS`
pub fn other_providers() -> Value {
    json!([
        {"id": "shinhan", "name": l("ui.a4e370749c1f"), "url": "https://www.shinhansec.com/siw/customer-center/channel/channel_homeTrading-indi_faq/contents.do", "status": l("ui.af23c9d256b4"), "note": l("ui.469f5cab7ddb")},
        {"id": "nh", "name": l("ui.89df3fb7d003"), "url": "https://www.nhsec.com/WMDoc.action?viewPage=%2FguestGuide%2Ftrading%2FdownLoadTrading.jsp", "status": l("ui.05a3bf2e8968"), "note": l("ui.5063678d6142")},
        {"id": "mirae", "name": l("ui.450703b4fb41"), "url": "https://securities.miraeasset.com/", "status": l("ui.687fbbdb70c2"), "note": l("ui.dd7672acf549")},
        {"id": "samsung", "name": l("ui.092760ce00d0"), "url": "https://www.samsungpop.com/ux/kor/customer/guide/workproductguide/downloadCenter.do", "status": l("ui.687fbbdb70c2"), "note": l("ui.9f9165dfdca7")}
    ])
}

/// What the JS took from `app` / registerBrokers options. Unset = absent (as in the headless harness).
#[derive(Clone, Default)]
pub struct Hooks {
    /// `app.pennyUsHistorySource?.()`
    pub us_history_source: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    pub toss_candles: Option<Arc<dyn Fn(Value) -> fe::BoxFut<Result<Value, fe::EngineError>> + Send + Sync>>,
    pub alpaca_daily_candles: Option<Arc<dyn Fn(Value) -> fe::BoxFut<Result<Value, fe::EngineError>> + Send + Sync>>,
    pub toss_quotes: Option<Arc<dyn Fn(Vec<String>) -> fe::BoxFut<Result<Vec<Value>, fe::EngineError>> + Send + Sync>>,
    /// `tossAccounts()` -> {accounts, failures}
    pub toss_accounts: Option<Arc<dyn Fn() -> BoxFut<R<Value>> + Send + Sync>>,
    /// `orderConfirm(o)` (unreachable while orders are off)
    pub confirm: Option<bo::ConfirmFn>,
    /// `app.openalgoSecurity?.locked`
    pub locked: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}
static HOOKS: OnceLock<RwLock<Hooks>> = OnceLock::new();
fn hooks() -> Hooks {
    HOOKS.get_or_init(Default::default).read().unwrap().clone()
}
pub fn set_hooks(h: Hooks) {
    *HOOKS.get_or_init(Default::default).write().unwrap() = h;
}
static JOURNAL: OnceLock<RwLock<Option<JournalFns>>> = OnceLock::new();
/// trade-journal's normalize / hash for `executions()` (the app: trade_journal.rs; tests: the fake)
pub fn set_journal(j: JournalFns) {
    *JOURNAL.get_or_init(Default::default).write().unwrap() = Some(j);
}
fn journal() -> Option<JournalFns> {
    JOURNAL.get_or_init(Default::default).read().unwrap().clone()
}

struct Sub {
    win: u64,
    provider: Value,
    symbols: Value,
}

pub struct Backend {
    ctx: Arc<Ctx>,
    file: PathBuf,
    /// the settings last read or written
    good: Mutex<Option<Value>>,
    saving: Mutex<()>,
    engines: Mutex<Vec<(String, Arc<AnyEngine>)>>,
    pages: Mutex<Vec<(String, f64, SharedR)>>,
    flows: Mutex<Vec<(String, f64, SharedR)>>,
    subs: Mutex<Vec<Sub>>,
    aggregate: Mutex<Option<SharedR>>,
    orders: OrderService,
    me: Weak<Backend>,
}

static BACKEND: OnceLock<Arc<Backend>> = OnceLock::new();
pub fn backend() -> Option<Arc<Backend>> {
    BACKEND.get().cloned()
}

/// Node `path.isAbsolute` (win32)
fn is_absolute_win(p: &str) -> bool {
    let b = p.as_bytes();
    !b.is_empty() && (b[0] == b'/' || b[0] == b'\\' || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')))
}
/// Node `path.extname` (win32)
fn extname(p: &str) -> String {
    let base = p.rsplit(['/', '\\']).next().unwrap_or("");
    match base.rfind('.') {
        Some(i) if i > 0 => base[i..].to_string(),
        _ => String::new(),
    }
}

impl Backend {
    fn me(&self) -> Arc<Backend> {
        self.me.upgrade().expect("backend")
    }
    /// `read()`
    fn read(&self) -> Value {
        use penny_core::user_json::{self as uj, Stored};
        match uj::stored(&self.file) {
            Stored::Good(m @ Value::Object(_)) => {
                *self.good() = Some(m.clone());
                m
            }
            // held by another program: the keys last seen, never "no keys"
            Stored::Unreadable(e) => self.good().clone().unwrap_or_else(|| {
                crate::host::log(&format!("broker-settings.json cannot be read: {e}"));
                Self::fresh()
            }),
            Stored::Missing => {
                *self.good() = None;
                Self::fresh()
            }
            Stored::Good(_) | Stored::Bad => {
                uj::keep_bad(&self.file);
                Self::fresh()
            }
        }
    }
    fn fresh() -> Value {
        json!({"activeProvider": "toss", "profiles": {}})
    }
    fn good(&self) -> std::sync::MutexGuard<'_, Option<Value>> {
        self.good.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Held from the read to the write of a change: two changes at once (a saved token and the settings window) both stay.
    /// Only synchronous code runs under it.
    fn changing(&self) -> std::sync::MutexGuard<'_, ()> {
        self.saving.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// [`Backend::read`] for a change that is written back. Keys that cannot be read now are not replaced: the change fails.
    fn read_for_change(&self) -> R<Value> {
        match penny_core::user_json::stored(&self.file) {
            penny_core::user_json::Stored::Unreadable(e) => Err(format!("broker-settings.json: {e}")),
            _ => Ok(self.read()),
        }
    }
    /// `write(data)`: temp file + rename (tried again while a scanner or another reader holds the old file)
    fn write(&self, data: &Value) -> R<()> {
        let text = bc::pretty(data);
        let mut tries = 0;
        loop {
            match super::hub_common::write_atomic(&self.file, &text, true) {
                Err(_) if tries < 5 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                r => {
                    r.map_err(|e| e.to_string())?;
                    *self.good() = Some(data.clone());
                    return Ok(());
                }
            }
        }
    }
    fn stored(&self, p: &str) -> Value {
        let d = self.read();
        or(d.get("profiles").and_then(|x| x.get(p)), None).cloned().unwrap_or(json!({}))
    }
    /// `freeProfile()`
    pub fn free_profile(&self) -> Value {
        let d = self.read();
        let f = or(d.get("free"), None).cloned().unwrap_or(json!({}));
        let kr = f.get("kr").and_then(Value::as_str).filter(|x| FREE_KR.contains(x)).unwrap_or("penny");
        let us = f.get("us").and_then(Value::as_str).filter(|x| FREE_US.contains(x)).unwrap_or("penny");
        json!({"kr": kr, "us": us})
    }
    fn alpaca_keys(&self) -> Option<fe::AlpacaKeys> {
        let c: Value = serde_json::from_str(&std::fs::read_to_string(self.ctx.user_data.join("alpaca.json")).ok()?).ok()?;
        if (!truthy(c.get("keyId")) && !truthy(c.get("keyIdEncrypted"))) || !truthy(c.get("secret")) {
            return None;
        }
        let strict = |v: Option<&Value>| -> Option<String> {
            let t = bc::ss::decrypt(v);
            (!t.is_empty()).then_some(t)
        };
        let key_id = if truthy(c.get("keyIdEncrypted")) { strict(c.get("keyIdEncrypted"))? } else { s(c.get("keyId")) };
        Some(fe::AlpacaKeys { key_id, secret: strict(c.get("secret"))? })
    }
    /// `scope(p)`
    fn scope(&self, p: &str) -> String {
        if p == "free" {
            let f = self.free_profile();
            return format!("free-yahoo-v2-{}-{}", s(f.get("kr")), s(f.get("us")));
        }
        let c = self.stored(p);
        let venue = if ["ls", "kb", "meritz", "daishin"].contains(&p) { "krx".to_string() } else { s(Some(or(c.get("venue"), Some(&json!("integrated"))).unwrap())) };
        format!("{p}-{}-{venue}", if truthy(c.get("demo")) { "demo" } else { "real" })
    }
    /// `profile(p)`: the stored profile with the secrets decrypted
    pub fn profile(&self, p: &str) -> Value {
        let r = self.stored(p);
        let token = serde_json::from_str::<Value>(&{
            let t = bc::ss::decrypt(r.get("tokenEncrypted"));
            if t.is_empty() {
                "null".to_string()
            } else {
                t
            }
        })
        .ok();
        let mut m = match r.clone() {
            Value::Object(o) => o,
            _ => Map::new(),
        };
        m.insert("appKey".into(), json!(bc::ss::decrypt(r.get("appKeyEncrypted"))));
        m.insert("appSecret".into(), json!(bc::ss::decrypt(r.get("appSecretEncrypted"))));
        m.insert("accountNumber".into(), json!(bc::ss::decrypt(r.get("accountNumberEncrypted"))));
        match token {
            Some(t) => {
                m.insert("token".into(), t);
            }
            None => {
                m.shift_remove("token");
            }
        }
        Value::Object(m)
    }
    fn check(p: Option<&Value>) -> R<String> {
        match p.and_then(Value::as_str) {
            Some(x) if x == "free" || be::is_provider(x) => Ok(x.to_string()),
            _ => Err(l("ui.76b8448bc52e")),
        }
    }
    fn engine_of(&self, p: &str) -> Option<Arc<AnyEngine>> {
        self.engines.lock().unwrap().iter().find(|(k, _)| k == p).map(|x| x.1.clone())
    }
    fn remove_engine(&self, p: &str) {
        self.engines.lock().unwrap().retain(|(k, _)| k != p);
    }
    fn listener(&self, p: &str) -> StreamFn {
        let (me, p) = (self.me.clone(), p.to_string());
        Arc::new(move |payload: Value| {
            let Some(b) = me.upgrade() else { return };
            let wins: Vec<u64> = b.subs.lock().unwrap().iter().filter(|x| x.provider == json!(p)).map(|x| x.win).collect();
            for w in wins {
                b.ctx.emit(w, "stream:event", vec![crate::ipc::wrap(payload.clone())]);
            }
        })
    }
    /// `getEngine(p)`
    pub fn get_engine(&self, p: &str) -> R<Arc<AnyEngine>> {
        if p == "free" {
            if let Some(e) = self.engine_of("free") {
                return Ok(e);
            }
            let me = self.me.clone();
            let h = hooks();
            let me2 = me.clone();
            let delegate = fe::Delegate {
                engine: Some(Arc::new(move |id: &str| me.upgrade().and_then(|b| b.get_engine(id).ok()).map(|e| e as Arc<dyn fe::ChildEngine>))),
                us_history_source: Some(h.us_history_source.clone().unwrap_or_else(|| Arc::new(|| None))),
                alpaca: Some(Arc::new(move || me2.upgrade().and_then(|b| b.alpaca_keys()))),
                alpaca_daily_candles: h.alpaca_daily_candles.clone(),
                toss_candles: h.toss_candles.clone(),
                toss_quotes: h.toss_quotes.clone(),
            };
            let e = FreeEngine::new(&self.free_profile(), None, Some(delegate));
            e.on_stream(self.listener("free"));
            let any = Arc::new(AnyEngine::Free(e));
            self.engines.lock().unwrap().push(("free".into(), any.clone()));
            return Ok(any);
        }
        Self::check(Some(&json!(p)))?;
        if let Some(e) = self.engine_of(p) {
            return Ok(e);
        }
        let mut config = self.profile(p);
        if p == "kb" || p == "ls" {
            let src = std::fs::read_to_string(self.ctx.root.join("renderer").join("korea-symbols.mjs")).map_err(|e| e.to_string())?;
            let (a, b) = (src.find('[').unwrap_or(0), src.rfind(']').map(|i| i + 1).unwrap_or(0));
            let rows: Value = serde_json::from_str(src.get(a..b).unwrap_or("")).map_err(|e| e.to_string())?;
            let k: Vec<Value> = rows.as_array().cloned().unwrap_or_default().into_iter().filter(|r| r.get("exchange") == Some(&json!("KOSDAQ"))).map(|r| r.get("symbol").cloned().unwrap_or(Value::Null)).collect();
            config["kosdaq"] = Value::Array(k);
        }
        let any = if p == "daishin" {
            let e = DaishinEngine::new(config, None, &self.ctx.root);
            Arc::new(AnyEngine::Daishin(e))
        } else {
            let (me, pp) = (self.me.clone(), p.to_string());
            let save: be::SaveToken = Arc::new(move |token: Value| {
                let Some(b) = me.upgrade() else { return Ok(()) };
                let enc = bc::ss::encrypt(&bc::stringify(&token))?;
                let _one = b.changing();
                let mut data = b.read_for_change()?;
                if !data.get("profiles").is_some_and(|x| !x.is_null()) {
                    data["profiles"] = json!({});
                }
                if !data["profiles"].get(&pp).is_some_and(|x| !x.is_null()) {
                    data["profiles"][&pp] = json!({});
                }
                data["profiles"][&pp]["tokenEncrypted"] = json!(enc);
                b.write(&data)
            });
            Arc::new(AnyEngine::Broker(BrokerEngine::new(p, config, save, None)?))
        };
        any.on_stream(self.listener(p));
        self.engines.lock().unwrap().push((p.to_string(), any.clone()));
        Ok(any)
    }
    /// `list()`
    pub fn list(&self) -> Value {
        let d = self.read();
        let engines = self.engines.lock().unwrap().iter().map(|(k, e)| (k.clone(), e.state())).collect::<Vec<_>>();
        let providers: Vec<Value> = be::IDS
            .iter()
            .map(|id| {
                let c = self.profile(id);
                let mut m = Map::new();
                m.insert("id".into(), json!(id));
                if let Some(Value::Object(info)) = be::provider_info(id) {
                    m.extend(info);
                }
                m.insert("demo".into(), json!(truthy(c.get("demo"))));
                m.insert("venue".into(), if ["ls", "kb", "meritz", "daishin"].contains(id) { json!("krx") } else { or(c.get("venue"), Some(&json!("integrated"))).cloned().unwrap() });
                m.insert("configured".into(), json!(if *id == "daishin" { c.get("enabled") == Some(&json!(true)) } else { truthy(c.get("appKey")) && truthy(c.get("appSecret")) }));
                m.insert("state".into(), json!(engines.iter().find(|(k, _)| k == id).map(|x| x.1.clone()).filter(|x| !x.is_empty()).unwrap_or_else(|| "idle".into())));
                m.insert("hasKey".into(), json!(truthy(c.get("appKey"))));
                m.insert("hasSecret".into(), json!(truthy(c.get("appSecret"))));
                m.insert("hasAccountNumber".into(), json!(truthy(c.get("accountNumber"))));
                m.insert("bridgePython".into(), if *id == "daishin" { or(c.get("bridgePython"), Some(&json!(""))).cloned().unwrap() } else { json!("") });
                let max = bc::n(c.get("maxOrderKrw"));
                m.insert("orders".into(), if bo::order_provider(id).is_some() { json!({"liveOrders": truthy(c.get("liveOrders")), "maxOrderKrw": bc::num(if max > 0.0 { max } else { bo::DEFAULT_LIMIT_KRW })}) } else { Value::Null });
                Value::Object(m)
            })
            .collect();
        json!({"activeProvider": or(d.get("activeProvider"), Some(&json!("toss"))).cloned().unwrap(), "providers": providers, "others": other_providers()})
    }
    /// `handle()`: the envelope and the redaction by every engine
    fn envelope(&self, r: R<Value>) -> Value {
        match r {
            Ok(v) => json!({"ok": true, "data": crate::ipc::wrap(v)}),
            Err(mut m) => {
                let es: Vec<Arc<AnyEngine>> = self.engines.lock().unwrap().iter().map(|x| x.1.clone()).collect();
                for e in es {
                    if let Some(r) = e.redact(&m) {
                        m = r;
                    }
                }
                json!({"ok": false, "error": {"message": m}})
            }
        }
    }
    /// `update()`: run each provider's engine for the union of the windows' symbols; stop the rest
    fn update(&self) -> R<()> {
        let mut grouped: Vec<(String, Vec<Value>)> = vec![];
        let subs: Vec<(Value, Value)> = self.subs.lock().unwrap().iter().map(|x| (x.provider.clone(), x.symbols.clone())).collect();
        for (p, syms) in subs {
            if p == json!("toss") {
                continue;
            }
            let key = s(Some(&p));
            let list: Vec<Value> = match syms {
                Value::Array(a) => a,
                Value::String(t) => t.chars().map(|c| json!(c.to_string())).collect(),
                x if !truthy(Some(&x)) => vec![],
                _ => return Err("r.symbols is not iterable".into()),
            };
            let i = match grouped.iter().position(|(k, _)| *k == key) {
                Some(i) => i,
                None => {
                    grouped.push((key, vec![]));
                    grouped.len() - 1
                }
            };
            for x in list {
                if !grouped[i].1.iter().any(|y| be::bc_same(y, &x)) {
                    grouped[i].1.push(x);
                }
            }
        }
        let kr = s(self.free_profile().get("kr"));
        let keep = if grouped.iter().any(|(k, _)| k == "free") && FREE_KR[1..].contains(&kr.as_str()) { kr } else { String::new() };
        let es: Vec<(String, Arc<AnyEngine>)> = self.engines.lock().unwrap().clone();
        for (p, e) in es {
            if p != keep && grouped.iter().find(|(k, _)| *k == p).is_none_or(|x| x.1.is_empty()) {
                e.stop();
            }
        }
        for (p, symbols) in grouped {
            if !symbols.is_empty() {
                self.get_engine(&p)?.subscribe(&symbols)?;
            }
        }
        Ok(())
    }
    fn drop_pages(&self, prefix: &str) {
        self.pages.lock().unwrap().retain(|(k, _, _)| !k.starts_with(prefix));
    }

    // ------------------------------------------------------------ channels
    fn free_set(&self, req: &Value) -> R<Value> {
        let kr = s(req.get("kr"));
        let us = s(Some(or(req.get("us"), Some(&json!("penny"))).unwrap()));
        if !FREE_KR.contains(&kr.as_str()) || !FREE_US.contains(&us.as_str()) {
            return Err(l("ui.8ea750fefb65"));
        }
        let one = self.changing();
        let mut data = self.read_for_change()?;
        data["free"] = json!({"kr": kr, "us": us});
        self.write(&data)?;
        drop(one);
        if let Some(e) = self.engine_of("free") {
            e.stop();
        }
        self.remove_engine("free");
        self.drop_pages("free|");
        self.update()?;
        Ok(self.free_profile())
    }
    fn save(&self, req: &Value) -> R<Value> {
        let one = self.changing();
        let mut data = self.read_for_change()?;
        if !data.get("profiles").is_some_and(|x| !x.is_null()) {
            data["profiles"] = json!({});
        }
        if let Some(a) = req.get("activeProvider") {
            if a != &json!("toss") {
                Self::check(Some(a))?;
            }
            data["activeProvider"] = a.clone();
        }
        if truthy(req.get("provider")) {
            let p = Self::check(req.get("provider"))?;
            let old = or(data["profiles"].get(&p), None).cloned().unwrap_or(json!({}));
            let mut next = match old.clone() {
                Value::Object(o) => o,
                _ => Map::new(),
            };
            if let Some(v) = req.get("venue") {
                if v != &json!("krx") && v != &json!("integrated") {
                    return Err(l("ui.aff0a6788f3a"));
                }
            }
            if let Some(d) = req.get("demo") {
                if !d.is_boolean() {
                    return Err(l("ui.35316491b1d5"));
                }
            }
            if ["kb", "meritz", "daishin"].contains(&p.as_str()) && truthy(req.get("demo")) {
                return Err(l("ui.18ae8471dced"));
            }
            let mut changed = false;
            if p == "daishin" {
                if truthy(req.get("appKey")) || truthy(req.get("appSecret")) {
                    return Err(l("ui.24e4eba81a69"));
                }
                next.insert("enabled".into(), json!(true));
                if let Some(bp) = req.get("bridgePython") {
                    let exe = bc::trim(&s(Some(bp)));
                    if !exe.is_empty() && (!is_absolute_win(&exe) || extname(&exe).to_lowercase() != ".exe" || !std::path::Path::new(&exe).exists()) {
                        return Err(l("ui.a3bb3910cc0d"));
                    }
                    if next.get("bridgePython") != Some(&json!(exe)) {
                        changed = true;
                    }
                    next.insert("bridgePython".into(), json!(exe));
                }
            }
            if let Some(a) = req.get("accountNumber") {
                if p != "kis" {
                    return Err(l("ui.3b3d6940a761"));
                }
                let n: String = s(Some(a)).chars().filter(|c| *c != '-' && !js::is_js_ws(*c)).collect();
                if !n.is_empty() && !(n.len() == 10 && n.bytes().all(|b| b.is_ascii_digit())) {
                    return Err(l("ui.c39e116e86c1"));
                }
                next.insert("accountNumberEncrypted".into(), json!(if n.is_empty() { String::new() } else { bc::ss::encrypt(&n)? }));
                changed = true;
            }
            for key in ["appKey", "appSecret"] {
                if truthy(req.get(key)) {
                    next.insert(format!("{key}Encrypted"), json!(bc::ss::encrypt(&bc::trim(&s(req.get(key))))?));
                    changed = true;
                }
            }
            for key in ["demo", "venue"] {
                if let Some(v) = req.get(key) {
                    next.insert(key.into(), v.clone());
                    if !js::strict_eq(old.get(key), next.get(key)) {
                        changed = true;
                    }
                }
            }
            if let Some(lo) = req.get("liveOrders") {
                if bo::order_provider(&p).is_none() {
                    return Err(l("ui.afa77503ffdc"));
                }
                let Some(b) = lo.as_bool() else { return Err(l("ui.f45c83950716")) };
                if b && !(truthy(next.get("appKeyEncrypted")) && truthy(next.get("appSecretEncrypted"))) {
                    return Err(l("ui.670e28eb2421"));
                }
                next.insert("liveOrders".into(), json!(b));
            }
            if let Some(m) = req.get("maxOrderKrw") {
                let x = bc::n(Some(m));
                if !(x.is_finite() && x.fract() == 0.0 && x.abs() <= 9_007_199_254_740_991.0) || !(10000.0..=1_000_000_000.0).contains(&x) {
                    return Err(l("ui.4f8cf868a9d3"));
                }
                next.insert("maxOrderKrw".into(), bc::num(x));
            }
            // a new key, account or environment means a different destination: real orders must be turned on again
            if changed && req.get("liveOrders").is_none() {
                next.insert("liveOrders".into(), json!(false));
            }
            if changed {
                self.flows.lock().unwrap().clear();
                next.shift_remove("tokenEncrypted");
                if let Some(e) = self.engine_of(&p) {
                    e.stop();
                }
                self.remove_engine(&p);
                self.drop_pages(&format!("{p}|"));
            }
            data["profiles"][&p] = Value::Object(next);
        }
        self.write(&data)?;
        drop(one);
        Ok(self.list())
    }
    async fn test(&self, req: &Value) -> R<Value> {
        let p = Self::check(req.get("provider"))?;
        let e = self.get_engine(&p)?;
        e.access_token().await?;
        let r = e.candles(&json!({"symbol": "005930", "interval": "1d", "adjusted": true})).await?;
        let n = r.get("candles").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
        if n == 0 {
            return Err(l("ui.8e04306b7be5"));
        }
        Ok(json!({"authenticated": true, "candles": n, "provider": p}))
    }
    async fn candles(&self, req: &Value) -> R<Value> {
        let p = Self::check(req.get("provider"))?;
        let us = if p == "free" { hooks().us_history_source.and_then(|f| f()).map(Value::String).unwrap_or(Value::Null) } else { Value::Null };
        let key = format!("{p}|{}|{}", self.scope(&p), bc::stringify(&json!([req.get("symbol"), req.get("interval"), req.get("before"), req.get("adjusted"), us])));
        let now = bc::now();
        let ttl = if truthy(req.get("before")) { 300000.0 } else { 2500.0 };
        let old = self.pages.lock().unwrap().iter().find(|(k, _, _)| *k == key).cloned();
        if let Some((_, at, task)) = old {
            if now - at < ttl {
                return task.await;
            }
        }
        let (me, r2, p2) = (self.me(), req.clone(), p.clone());
        let fut: BoxFut<R<Value>> = Box::pin(async move {
            let data = me.get_engine(&p2)?.candles(&r2).await?;
            let adjusted = bc::nn(r2.get("adjusted"), Some(&json!(true))).cloned().unwrap();
            let wreq = bc::spread(&r2, vec![("adjusted", adjusted)]);
            let scope = if data.get("source") == Some(&json!("alpaca")) && r2.get("interval") == Some(&json!("1d")) { "alpaca".to_string() } else { me.scope(&p2) };
            Ok(match super::market_data::engine().write(&wreq, &data, Some(&scope)).await {
                Ok(saved) => {
                    let mut out = bc::spread(&data, vec![]);
                    if let Some(r) = saved.get("reset") {
                        out["historyReset"] = r.clone();
                    }
                    out
                }
                Err(_) => bc::spread(&data, vec![("cacheWriteFailed", json!(true))]),
            })
        });
        let task = fut.shared();
        {
            let mut pages = self.pages.lock().unwrap();
            pages.retain(|(k, _, _)| *k != key);
            pages.push((key.clone(), now, task.clone()));
            while pages.len() > 256 {
                let _ = pages.remove(0);
            }
        }
        let r = task.await;
        if r.is_err() {
            self.pages.lock().unwrap().retain(|(k, _, _)| *k != key);
        }
        r
    }
    async fn flow(&self, req: &Value) -> R<Value> {
        let p = Self::check(req.get("provider"))?;
        let mode = if truthy(req.get("mode")) { s(req.get("mode")) } else { "daily".into() };
        let key = format!("{p}|{}|{}|{mode}", self.scope(&p), s(req.get("symbol")));
        let now = bc::now();
        let cached = self.flows.lock().unwrap().iter().find(|(k, _, _)| *k == key).cloned();
        if let Some((_, at, task)) = cached {
            if now - at < 30000.0 {
                return task.await;
            }
        }
        let e = self.get_engine(&p)?;
        let r2 = req.clone();
        let fut: BoxFut<R<Value>> = Box::pin(async move { super::broker_flow::load_flow(e.as_ref(), Some(&r2)).await });
        let task = fut.shared();
        {
            let mut flows = self.flows.lock().unwrap();
            flows.retain(|(k, _, _)| *k != key);
            flows.push((key.clone(), now, task.clone()));
            while flows.len() > 64 {
                let _ = flows.remove(0);
            }
        }
        let r = task.await;
        if r.is_err() {
            self.flows.lock().unwrap().retain(|(k, _, _)| *k != key);
        }
        r
    }
    /// returned `accountSnapshot()`: Toss + every configured real broker account, one job at a time
    pub async fn account_snapshot(&self) -> R<Value> {
        let job = self.aggregate.lock().unwrap().clone();
        if let Some(j) = job {
            return j.await;
        }
        let me = self.me();
        let fut: BoxFut<R<Value>> = Box::pin(async move {
            let (mut accounts, mut failures): (Vec<Value>, Vec<Value>) = (vec![], vec![]);
            if let Some(ta) = hooks().toss_accounts {
                match ta().await {
                    Ok(t) => {
                        accounts.extend(t.get("accounts").and_then(Value::as_array).cloned().unwrap_or_default());
                        failures.extend(t.get("failures").and_then(Value::as_array).cloned().unwrap_or_default());
                    }
                    Err(_) => failures.push(json!({"provider": "toss", "error": l("ui.e078acae6477")})),
                }
            }
            let configs: Vec<String> = me
                .list()
                .get("providers")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|p| truthy(p.get("configured")) && !truthy(p.get("demo")) && ACCOUNT_IDS.contains(&p["id"].as_str().unwrap_or("")))
                .map(|p| s(p.get("id")))
                .collect();
            use futures_util::stream::{FuturesUnordered, StreamExt as _};
            let mut jobs = FuturesUnordered::new();
            for id in configs {
                let me = me.clone();
                jobs.push(async move {
                    let r = match me.get_engine(&id) {
                        Ok(e) => accts::fetch_account(&e).await,
                        Err(x) => Err(x),
                    };
                    (id, r)
                });
            }
            while let Some((id, r)) = jobs.next().await {
                match r {
                    Ok(Value::Array(a)) => accounts.extend(a),
                    Ok(v) => accounts.push(v),
                    Err(e) => {
                        let red = me.engine_of(&id).and_then(|x| x.redact(&e)).filter(|x| !x.is_empty()).unwrap_or_else(|| l("ui.56935e39bb2e"));
                        failures.push(json!({"provider": id, "error": red}));
                    }
                }
            }
            Ok(accts::aggregate_accounts(&accounts, failures))
        });
        let task = fut.shared();
        *self.aggregate.lock().unwrap() = Some(task.clone());
        let r = task.await;
        *self.aggregate.lock().unwrap() = None;
        r
    }
    /// returned `executions(options)`: one batch per configured broker (only 한국투자 / 키움 have executions)
    pub async fn executions(&self, opts: &Value) -> Value {
        let mut batches = vec![];
        let o = bx::ExecOpts::from_value(opts);
        for p in self.list().get("providers").and_then(Value::as_array).cloned().unwrap_or_default() {
            if !truthy(p.get("configured")) {
                continue;
            }
            let id = s(p.get("id"));
            let name = s(p.get("name"));
            if id != "kis" && id != "kiwoom" {
                batches.push(json!({"records": [], "warnings": [format!("{name}{}", l("ui.b2541af5c984"))]}));
                continue;
            }
            let r = match (self.get_engine(&id), journal()) {
                (Ok(e), Some(j)) => bx::fetch_executions(&e, &o, &j).await,
                (Err(x), _) => Err(x),
                (_, None) => Err("trade-journal is not connected".into()), // only in the harness before __test:broker:journal-fake
            };
            batches.push(r.unwrap_or_else(|_| json!({"records": [], "warnings": [format!("{name}{}", l("ui.ac747e2aacdc"))]})));
        }
        Value::Array(batches)
    }
    fn order_accounts(&self) -> Value {
        Value::Array(
            bo::ORDER_IDS
                .iter()
                .map(|p| match self.orders.account(p) {
                    Ok(a) => {
                        let mut m = be::obj_of(a);
                        for (k, v) in be::obj_of(self.orders.mode(p)) {
                            m.insert(k, v);
                        }
                        m.insert("ready".into(), json!(true));
                        Value::Object(m)
                    }
                    Err(e) => json!({"provider": p, "label": bo::order_provider(p).unwrap().0, "ready": false, "error": e}),
                })
                .collect(),
        )
    }
    fn order_provider(req: &Value) -> R<String> {
        match req.get("provider").and_then(Value::as_str) {
            Some(p) if bo::order_provider(p).is_some() => Ok(p.to_string()),
            _ => Err(l("ui.6fda0b85b784")),
        }
    }
    async fn account_broker(&self, req: &Value) -> R<Value> {
        let p = Self::check(req.get("provider"))?;
        if !ACCOUNT_IDS.contains(&p.as_str()) {
            return Err(l("ui.c4803ce49beb"));
        }
        let configured = self.list()["providers"].as_array().and_then(|a| a.iter().find(|x| x["id"] == json!(p)).cloned()).is_some_and(|x| truthy(x.get("configured")));
        if !configured {
            return Err(format!("{}{}", be::name_of(&p), l("ui.e884ab71f864")));
        }
        let e = self.get_engine(&p)?;
        match accts::fetch_account(&e).await {
            Ok(Value::Array(a)) => Ok(Value::Array(a)),
            Ok(v) => Ok(json!([v])),
            Err(x) => Err(self.engine_of(&p).and_then(|e| e.redact(&x)).filter(|t| !t.is_empty()).unwrap_or(x)),
        }
    }
    async fn history(&self, req: &Value) -> R<Value> {
        let p = Self::check(req.get("provider"))?;
        let adjusted = bc::nn(req.get("adjusted"), Some(&json!(true))).cloned().unwrap();
        super::market_data::engine().get_bars(&bc::spread(req, vec![("adjusted", adjusted)]), Some(&self.scope(&p))).await
    }
    fn subscribe(&self, win: u64, req: &Value) -> R<Value> {
        let prov = req.get("provider").cloned().unwrap_or(Value::Null);
        if prov != json!("toss") {
            Self::check(Some(&prov))?;
        }
        let symbols = or(req.get("symbols"), None).cloned().unwrap_or(json!([]));
        {
            let mut subs = self.subs.lock().unwrap();
            match subs.iter_mut().find(|x| x.win == win) {
                Some(x) => {
                    x.provider = prov.clone();
                    x.symbols = symbols;
                }
                None => subs.push(Sub { win, provider: prov.clone(), symbols }),
            }
        }
        self.update()?;
        let state = if prov == json!("toss") { "idle".to_string() } else { self.engine_of(&s(Some(&prov))).map(|e| e.state()).filter(|x| !x.is_empty()).unwrap_or_else(|| "idle".into()) };
        Ok(json!({"state": state}))
    }
    fn portal(&self, req: &Value) -> R<Value> {
        let p = req.get("provider").and_then(Value::as_str).unwrap_or("");
        let info = be::provider_info(p).or_else(|| other_providers().as_array().unwrap().iter().find(|x| x["id"] == json!(p)).cloned());
        let Some(info) = info.filter(|_| req.get("provider").is_some_and(Value::is_string)) else { return Err(l("ui.a8d8c4c36895")) };
        if let Some(t) = req.get("target") {
            if t != &json!("guide") && t != &json!("portal") {
                return Err(l("ui.c58b8c967bf5"));
            }
        }
        let url = if req.get("target") == Some(&json!("portal")) { s(info.get("url")) } else { s(or(info.get("guideUrl"), info.get("url"))) };
        super::market_common::open_external(&self.ctx, &url)?;
        Ok(json!({"opened": true}))
    }
}

/// `attachBrokerWindow(w)`: nothing to do until it closes (events go to subscribed windows)
pub fn attach_window(_win: u64) {}
/// `w.on('closed')` of an attached window
pub fn window_closed(win: u64) {
    if let Some(b) = backend() {
        b.subs.lock().unwrap().retain(|x| x.win != win);
        let _ = b.update();
    }
}
/// app 'will-quit': stop every engine (sockets, timers, the daishin bridge)
pub fn shutdown() {
    if let Some(b) = backend() {
        let es: Vec<Arc<AnyEngine>> = b.engines.lock().unwrap().iter().map(|x| x.1.clone()).collect();
        for e in es {
            e.stop();
        }
    }
}
/// returned `accountSnapshot()` (trade-journal-ipc / sidecar stand-in)
pub async fn account_snapshot() -> R<Value> {
    match backend() {
        Some(b) => b.account_snapshot().await,
        None => Err("broker-backend not registered".into()),
    }
}
/// returned `executions(options)`
pub async fn executions(opts: &Value) -> Value {
    match backend() {
        Some(b) => b.executions(opts).await,
        None => json!([]),
    }
}

fn app_hooks(ctx: &Arc<Ctx>) -> Hooks {
    let ee = |e: super::hub_common::ApiErr| fe::EngineError::new(e.message);
    let c2 = ctx.clone();
    Hooks {
        us_history_source: Some(Arc::new(|| Some(super::toss_backend::us_history_source()))),
        toss_candles: Some(Arc::new(move |req: Value| Box::pin(super::toss_backend::toss_candles(req).map(move |r| r.map_err(ee))))),
        alpaca_daily_candles: Some(Arc::new(move |req: Value| Box::pin(super::toss_backend::alpaca_daily_candles(req).map(move |r| r.map_err(ee))))),
        toss_quotes: Some(Arc::new(move |symbols: Vec<String>| {
            Box::pin(super::toss_backend::toss_quotes(symbols).map(move |r| match r {
                Ok(Value::Array(a)) => Ok(a),
                Ok(_) => Err(fe::EngineError::new("quotes is not iterable")),
                Err(x) => Err(ee(x)),
            }))
        })),
        toss_accounts: Some(Arc::new(|| Box::pin(async { super::toss_backend::aggregate_accounts_with(&accts::from_toss_value).await.map_err(|e| e.message) }))),
        confirm: Some(Arc::new(move |o: Value| {
            let ctx = c2.clone();
            Box::pin(async move {
                let (kind, buttons, title, message, detail) = bo::confirm_texts(&o);
                super::toss_backend::show_message_box(&ctx, None, &kind, buttons, 1, Some(title), message, Some(detail)).await.map(|r| r == 0).unwrap_or(false)
            })
        })),
        locked: Some(Arc::new(super::security::locked)),
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    bc::set_harness(ctx.app.is_none());
    if ctx.app.is_some() {
        set_hooks(app_hooks(ctx));
        // trade-journal's normalize / hash for executions(), and executions() for trade-journal-ipc (registerJournal's
        // `brokers`). App only: the journal contract test scripts its own broker hook.
        set_journal(JournalFns { normalize: Arc::new(|r: Value| super::trade_journal::normalize(&r).ok().flatten()), hash: Arc::new(super::trade_journal::hash) });
        super::trade_journal_ipc::set_broker_executions(Some(Arc::new(|opts: Value| Box::pin(async move { Ok(Some(executions(&opts).await)) }))));
    }
    let ud = ctx.user_data.clone();
    let b = Arc::new_cyclic(|me: &Weak<Backend>| {
        let (m1, m2) = (me.clone(), me.clone());
        let audit_file = ud.join("trading_audit.jsonl");
        let orders = OrderService::new(
            Arc::new(move |p: &str| match m1.upgrade().ok_or("gone")?.get_engine(p)?.as_ref() {
                AnyEngine::Broker(e) => Ok(e.clone()),
                _ => Err(l("ui.5d71b14b38df")),
            }),
            Arc::new(move |p: &str| m2.upgrade().map(|b| b.profile(p)).unwrap_or(json!({}))),
            Arc::new(|o: Value| match hooks().confirm {
                Some(c) => c(o),
                None => Box::pin(async { false }),
            }),
            Arc::new(move |event: &str, detail: Value| {
                let mut m = Map::new();
                m.insert("at".into(), json!(bc::iso(bc::now()).unwrap_or_default()));
                m.insert("event".into(), json!(event));
                for (k, v) in be::obj_of(detail) {
                    m.insert(k, v);
                }
                bc::append(&audit_file, &format!("{}\n", bc::stringify(&Value::Object(m))));
            }),
            None,
            Arc::new(|| hooks().locked.map(|f| f()).unwrap_or(false)),
        );
        Backend { ctx: ctx.clone(), file: ud.join("broker-settings.json"), good: Mutex::new(None), saving: Mutex::new(()), engines: Mutex::new(vec![]), pages: Mutex::new(vec![]), flows: Mutex::new(vec![]), subs: Mutex::new(vec![]), aggregate: Mutex::new(None), orders, me: me.clone() }
    });
    let _ = BACKEND.set(b);
    fn req_of(c: &crate::ipc::Call) -> Value {
        let v = crate::ipc::unwrap(c.arg(0).clone());
        if truthy(Some(&v)) {
            v
        } else {
            json!({})
        }
    }
    fn bk() -> Arc<Backend> {
        backend().expect("broker backend")
    }
    r.handle("broker:list", |_c| async move {
        let b = bk();
        Ok(b.envelope(Ok(b.list())))
    });
    r.handle("free:get", |_c| async move {
        let b = bk();
        Ok(b.envelope(Ok(b.free_profile())))
    });
    r.handle("free:set", |c| async move {
        let b = bk();
        Ok(b.envelope(b.free_set(&req_of(&c))))
    });
    r.handle("broker:save", |c| async move {
        let b = bk();
        Ok(b.envelope(b.save(&req_of(&c))))
    });
    r.handle("broker:test", |c| async move {
        let b = bk();
        let r = b.test(&req_of(&c)).await;
        Ok(b.envelope(r))
    });
    r.handle("broker:candles", |c| async move {
        let b = bk();
        let r = b.candles(&req_of(&c)).await;
        Ok(b.envelope(r))
    });
    r.handle("broker:flow", |c| async move {
        let b = bk();
        let r = b.flow(&req_of(&c)).await;
        Ok(b.envelope(r))
    });
    r.handle("account:aggregate", |_c| async move {
        let b = bk();
        let r = b.account_snapshot().await;
        Ok(b.envelope(r))
    });
    r.handle("brokerOrder:accounts", |_c| async move {
        let b = bk();
        Ok(b.envelope(Ok(b.order_accounts())))
    });
    r.handle("brokerOrder:open", |c| async move {
        let b = bk();
        let r = match Backend::order_provider(&req_of(&c)) {
            Ok(p) => b.orders.open_orders(&p).await,
            Err(e) => Err(e),
        };
        Ok(b.envelope(r))
    });
    // source is never taken from the renderer: only this panel's own button can reach here
    r.handle("brokerOrder:place", |c| async move {
        let b = bk();
        let req = req_of(&c);
        let r = match Backend::order_provider(&req) {
            Ok(p) => {
                let input = json!({"intentId": req.get("intentId"), "symbol": req.get("symbol"), "side": req.get("side"), "orderType": req.get("orderType"), "quantity": req.get("quantity"), "price": req.get("price"), "referencePrice": req.get("referencePrice"), "provider": p});
                b.orders.place(&c.ctx, &input).await
            }
            Err(e) => Err(e),
        };
        Ok(b.envelope(r))
    });
    r.handle("brokerOrder:cancel", |c| async move {
        let b = bk();
        let req = req_of(&c);
        let r = match Backend::order_provider(&req) {
            Ok(p) => b.orders.cancel(&c.ctx, &json!({"provider": p, "orderNo": req.get("orderNo")})).await,
            Err(e) => Err(e),
        };
        Ok(b.envelope(r))
    });
    r.handle("account:broker", |c| async move {
        let b = bk();
        let r = b.account_broker(&req_of(&c)).await;
        Ok(b.envelope(r))
    });
    r.handle("broker:history", |c| async move {
        let b = bk();
        let r = b.history(&req_of(&c)).await;
        Ok(b.envelope(r))
    });
    r.handle("broker:subscribe", |c| async move {
        let b = bk();
        Ok(b.envelope(b.subscribe(c.win, &req_of(&c))))
    });
    r.handle("broker:portal", |c| async move {
        let b = bk();
        Ok(b.envelope(b.portal(&req_of(&c))))
    });
    // ---- internal: the sidecar stand-in (rust-host/hosted/broker-backend.cjs)
    r.handle("__broker:account-snapshot", |_c| async move {
        let b = bk();
        let r = b.account_snapshot().await;
        Ok(json!(match r {
            Ok(v) => json!({"ok": true, "data": crate::ipc::wrap(v)}),
            Err(m) => json!({"ok": false, "error": {"message": m}}),
        }))
    });
    r.handle("__broker:executions", |c| async move {
        let o = crate::ipc::unwrap(c.arg(0).clone());
        Ok(json!({"ok": true, "data": crate::ipc::wrap(executions(&o).await)}))
    });
    r.handle("__broker:closed", |c| async move {
        if let Some(w) = c.arg(0).as_u64() {
            window_closed(w);
        }
        Ok(Value::Null)
    });
    r.handle("__broker:others", |_c| async move { Ok(other_providers()) });
    if ctx.app.is_none() && std::env::var("PENNY_S10_TEST").as_deref() == Ok("1") {
        test::register(r);
    }
}

// ---------------------------------------------------------------- contract-test channels (harness only)
mod test {
    use super::*;
    use std::collections::HashMap;

    struct Entry {
        engine: AnyEngine,
        saved: Arc<Mutex<Vec<Value>>>,
    }
    static ENGINES: OnceLock<Mutex<HashMap<String, Arc<Entry>>>> = OnceLock::new();
    fn engines() -> std::sync::MutexGuard<'static, HashMap<String, Arc<Entry>>> {
        ENGINES.get_or_init(Default::default).lock().unwrap()
    }
    struct Svc {
        svc: OrderService,
        confirms: Arc<Mutex<Vec<Value>>>,
        audits: Arc<Mutex<Vec<Value>>>,
        answer: Arc<Mutex<bool>>,
        locked: Arc<Mutex<bool>>,
        profiles: Arc<Mutex<Value>>,
    }
    static SVCS: OnceLock<Mutex<HashMap<String, Arc<Svc>>>> = OnceLock::new();
    fn svcs() -> std::sync::MutexGuard<'static, HashMap<String, Arc<Svc>>> {
        SVCS.get_or_init(Default::default).lock().unwrap()
    }
    fn out(r: R<Value>) -> Value {
        match r {
            Ok(v) => json!({"ok": true, "value": crate::ipc::wrap(v)}),
            Err(m) => json!({"ok": false, "error": m}),
        }
    }
    fn mk_engine(id: &str, provider: &str, profile: Value, root: &std::path::Path, ctx: &Arc<Ctx>, win: u64) -> R<Arc<Entry>> {
        let saved = Arc::new(Mutex::new(vec![]));
        let sv = saved.clone();
        let engine = if provider == "daishin" {
            AnyEngine::Daishin(DaishinEngine::new(profile, None, root))
        } else {
            AnyEngine::Broker(BrokerEngine::new(
                provider,
                profile,
                Arc::new(move |t: Value| {
                    sv.lock().unwrap().push(t);
                    Ok(())
                }),
                None,
            )?)
        };
        let (ctx, id2) = (ctx.clone(), id.to_string());
        engine.on_stream(Arc::new(move |p: Value| ctx.emit(win, "__test:broker:stream", vec![json!(id2), crate::ipc::wrap(p)])));
        Ok(Arc::new(Entry { engine, saved }))
    }
    async fn lib(op: &str, a: &Value) -> R<Value> {
        let x = |i: usize| a.get(i).cloned().unwrap_or(Value::Null);
        let xs = |i: usize| s(a.get(i));
        Ok(match op {
            "normalizeRows" => Value::Array(be::normalize_rows(&xs(0), &x(1), &xs(2))?),
            "parseTrade" => Value::Array(be::parse_trade(&xs(0), &x(1), bc::n(a.get(2)))?),
            "kstStamp" => json!(be::kst_stamp(a.get(0), a.get(1))?),
            "kstParts" => be::kst_parts(bc::n(a.get(0)))?,
            "normalizeMeritz" => Value::Array(super::super::meritz_engine::normalize_meritz(&x(0), &xs(1), bc::n(a.get(2)))?),
            "validateBrokerOrder" => bo::validate_broker_order(&x(0))?,
            "estimateAmount" => bc::num(bo::estimate_amount(&x(0), a.get(1))?),
            "adapter" => {
                let (p, f) = (xs(0), xs(1));
                match f.as_str() {
                    "place" => bo::adapter_place(&p, &x(2), &x(3)),
                    "placed" => bo::adapter_placed(&p, &x(2)),
                    "cancel" => bo::adapter_cancel(&p, &x(2), &x(3)),
                    "open" => bo::adapter_open(&p, &x(2), bc::n(a.get(3)))?,
                    "rows" => Value::Array(bo::adapter_rows(&p, &x(2))),
                    "ok" => json!(bo::adapter_ok(&p, &x(2))),
                    "message" => json!(bo::adapter_message(&p, &x(2))),
                    _ => return Err("unknown adapter fn".into()),
                }
            }
            "confirmTexts" => {
                let (k, b, t, m, d) = bo::confirm_texts(&x(0));
                json!({"type": k, "buttons": b, "title": t, "message": m, "detail": d})
            }
            "normalizeAccount" => accts::normalize_account(&xs(0), &x(1))?,
            "aggregateAccounts" => accts::aggregate_accounts(x(0).as_array().map(|v| v.as_slice()).unwrap_or(&[]), x(1).as_array().cloned().unwrap_or_default()),
            "fromToss" => accts::from_toss(&x(0), &x(1))?,
            "normalizeTossFlow" => super::super::toss_flow::normalize_toss_flow(&x(0), &x(1), &x(2), bc::n(a.get(3)))?,
            "ko" => json!(bc::ko(bc::n(a.get(0)))),
            "macAddress" => json!(super::super::meritz_engine::mac_address()?),
            _ => return Err(format!("unknown op {op}")),
        })
    }
    pub fn register(r: &mut Router) {
        r.handle("__test:broker:lib", |c| async move {
            let op = c.arg(0).as_str().unwrap_or("").to_string();
            let args = crate::ipc::unwrap(c.args.get(1).cloned().unwrap_or(Value::Null));
            Ok(out(lib(&op, &args).await))
        });
        r.handle("__test:broker:engine", |c| async move {
            let p = crate::ipc::unwrap(c.arg(0).clone());
            let id = s(p.get("id"));
            let e = match mk_engine(&id, &s(p.get("provider")), p.get("profile").cloned().unwrap_or(json!({})), &c.ctx.root, &c.ctx, c.win) {
                Ok(e) => e,
                Err(m) => return Ok(out(Err(m))),
            };
            engines().insert(id, e);
            Ok(out(Ok(Value::Null)))
        });
        r.handle("__test:broker:call", |c| async move {
            let p = crate::ipc::unwrap(c.arg(0).clone());
            let Some(en) = engines().get(&s(p.get("id"))).cloned() else { return Ok(out(Err("no engine".into()))) };
            let a = p.get("args").cloned().unwrap_or(json!([]));
            let x = |i: usize| a.get(i).cloned().unwrap_or(Value::Null);
            let e = &en.engine;
            let r: R<Value> = match s(p.get("method")).as_str() {
                "accessToken" => e.access_token().await.map(Value::String),
                "candles" => e.candles(&x(0)).await,
                "request" => match e {
                    AnyEngine::Broker(b) => b.request(&s(a.get(0)), &x(1)).await.map(|r| json!({"data": r.data, "headers": {"tr_cont": r.header("tr_cont"), "cont-yn": r.header("cont-yn"), "next-key": r.header("next-key")}})),
                    AnyEngine::Daishin(d) => d.request(&s(a.get(0)), &x(1)).await,
                    _ => Err("no request".into()),
                },
                "subscribe" => e.subscribe(x(0).as_array().map(|v| v.as_slice()).unwrap_or(&[])).map(|_| Value::Null),
                "stop" => {
                    e.stop();
                    Ok(Value::Null)
                }
                "state" => Ok(json!({"state": e.state(), "symbols": match e { AnyEngine::Broker(b) => Value::Array(b.symbols()), AnyEngine::Daishin(d) => Value::Array(d.symbols()), _ => json!([]) }, "lastError": match e { AnyEngine::Broker(b) => json!(b.last_error()), _ => Value::Null }, "receivedTicks": match e { AnyEngine::Broker(b) => b.received_ticks(), AnyEngine::Daishin(d) => d.received_ticks(), _ => 0 }})),
                "saved" => Ok(Value::Array(en.saved.lock().unwrap().clone())),
                "redact" => Ok(json!(e.redact(&s(a.get(0))))),
                "fetchAccount" => accts::fetch_account(e).await,
                "fetchExecutions" => match journal() {
                    Some(j) => bx::fetch_executions(e, &bx::ExecOpts::from_value(&x(0)), &j).await,
                    None => Err("no journal".into()),
                },
                "loadFlow" => super::super::broker_flow::load_flow(e, Some(&x(0))).await,
                "accounts" => match e {
                    AnyEngine::Daishin(d) => d.accounts().await,
                    _ => Err("no accounts".into()),
                },
                "flow" => match e {
                    AnyEngine::Daishin(d) => d.flow(&x(0)).await,
                    _ => Err("no flow".into()),
                },
                m => Err(format!("unknown method {m}")),
            };
            Ok(out(r))
        });
        // fake trade-journal (same as the JS test's): normalize = r => r.quantity==='0' ? null : {...r, normalized:true};
        // hash = parts => 'h:' + JSON.stringify(parts)
        r.handle("__test:broker:journal-fake", |_c| async move {
            set_journal(JournalFns {
                normalize: Arc::new(|r: Value| if r.get("quantity") == Some(&json!("0")) { None } else { Some(bc::spread(&r, vec![("normalized", json!(true))])) }),
                hash: Arc::new(|p: &Value| format!("h:{}", bc::stringify(p))),
            });
            Ok(Value::Null)
        });
        // order service with fixed profiles / confirm answer / lock; `unreachable` runs the bodies behind ordersOff
        r.handle("__test:broker:orders", |c| async move {
            let p = crate::ipc::unwrap(c.arg(0).clone());
            let id = s(p.get("id"));
            let existing = svcs().get(&id).cloned();
            let sv = match existing {
                Some(x) => x,
                None => {
                    let profiles = Arc::new(Mutex::new(p.get("profiles").cloned().unwrap_or(json!({}))));
                    let (confirms, audits) = (Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new(vec![])));
                    let (answer, locked) = (Arc::new(Mutex::new(true)), Arc::new(Mutex::new(false)));
                    let engs: Arc<Mutex<HashMap<String, Arc<BrokerEngine>>>> = Arc::new(Mutex::new(HashMap::new()));
                    let (pr1, pr2, cf, au, an, lk) = (profiles.clone(), profiles.clone(), confirms.clone(), audits.clone(), answer.clone(), locked.clone());
                    let svc = OrderService::new(
                        Arc::new(move |pv: &str| {
                            if let Some(e) = engs.lock().unwrap().get(pv) {
                                return Ok(e.clone());
                            }
                            let prof = pr1.lock().unwrap().get(pv).cloned().unwrap_or(json!({}));
                            let e = BrokerEngine::new(pv, prof, Arc::new(|_t: Value| Ok(())), None)?;
                            engs.lock().unwrap().insert(pv.to_string(), e.clone());
                            Ok(e)
                        }),
                        Arc::new(move |pv: &str| pr2.lock().unwrap().get(pv).cloned().unwrap_or(json!({}))),
                        Arc::new(move |o: Value| {
                            cf.lock().unwrap().push(o);
                            let a = *an.lock().unwrap();
                            Box::pin(async move { a })
                        }),
                        Arc::new(move |ev: &str, d: Value| {
                            let mut m = Map::new();
                            m.insert("event".into(), json!(ev));
                            for (k, v) in be::obj_of(d) {
                                m.insert(k, v);
                            }
                            au.lock().unwrap().push(Value::Object(m));
                        }),
                        None,
                        Arc::new(move || *lk.lock().unwrap()),
                    );
                    let s2 = Arc::new(Svc { svc, confirms, audits, answer, locked, profiles });
                    svcs().insert(id.clone(), s2.clone());
                    s2
                }
            };
            if let Some(a) = p.get("answer").and_then(Value::as_bool) {
                *sv.answer.lock().unwrap() = a;
            }
            if let Some(a) = p.get("locked").and_then(Value::as_bool) {
                *sv.locked.lock().unwrap() = a;
            }
            if let Some(pp) = p.get("setProfiles") {
                *sv.profiles.lock().unwrap() = pp.clone();
            }
            let input = p.get("input").cloned().unwrap_or(json!({}));
            let pv = s(input.get("provider"));
            let r: R<Value> = match s(p.get("op")).as_str() {
                "place" => sv.svc.place_unreachable(&input).await,
                "cancel" => sv.svc.cancel_unreachable(&input).await,
                "placeOff" => sv.svc.place(&c.ctx, &input).await,
                "open" => sv.svc.open_orders(&pv).await,
                "account" => sv.svc.account(&pv),
                "mode" => Ok(sv.svc.mode(&pv)),
                "check" => sv.svc.check(&pv),
                "fingerprint" => Ok(json!(sv.svc.fingerprint(&input))),
                "log" => Ok(json!({"confirms": sv.confirms.lock().unwrap().clone(), "audits": sv.audits.lock().unwrap().clone()})),
                o => Err(format!("unknown op {o}")),
            };
            Ok(out(r))
        });
    }
}
