//! Port of `trading-agents-window.cjs`: the TradingAgents window and its channels `trading-agents:open`, `:context`,
//! `:run`, `:cancel`, `:history`, `:load`, `:export`, `:chart` (all `{ok,data}` / `{ok:false,error:{message}}`, requests
//! only from the TradingAgents window or the main window), event `trading-agents:event` to the TradingAgents window.
//! The engine is trading_agents.rs (agent-bridge LLM, app data adapter, reports in `<userData>/trading-agents`).
//!
//! Host wiring (integrator, plan 10.7): [`open_window`] creates the window through `wins::create` with the JS options;
//! the window id comes from [`set_window_alloc`] (the host's id counter; default: ids from 9000 up). [`cancel_all`] on
//! `before-quit`. `app.openalgoTradingAgents.open(p)` of other modules = [`open`].
//! The frameless title strip, the `will-navigate` guard, the pop-up deny and safe-load come from the window modules
//! (win_common / frameless / safe_load, plan 10.7). History order compares `createdAt` by code units (JS `localeCompare`).
//! Contract-test mode (`PENNY_S10_TEST=1`, headless): a fake TradingAgents window (id 2), a scripted fake agent-bridge
//! and fake news / financial / main-window answers (`__test:ta:*`), identical to the fakes in
//! rust-host/tests/contract-s10-agents2.cjs; market-data and Fear & Greed (saved file) are the real ports.
use super::agents2_common::*;
use super::trading_agents as ta;
use crate::ipc::{Ctx, Router};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

fn tw(key: &str) -> &'static str {
    let en = super::main_locale::language() == "en";
    match (key, en) {
        ("sender", false) => "허용되지 않은 창의 요청입니다.",
        ("main", false) => "메인 창이 닫혀 있습니다.",
        ("symbol", false) => "종목 코드가 올바르지 않습니다.",
        ("id", false) => "보고서 ID가 올바르지 않습니다.",
        ("missing", false) => "보고서를 찾을 수 없습니다.",
        ("busy", false) => "동시에 돌릴 수 있는 분석은 2개까지입니다.",
        ("format", false) => "내보내기 형식은 md 또는 html입니다.",
        ("load", false) => "TradingAgents 창",
        ("title", false) => " · TradingAgents",
        ("save", false) => "보고서 내보내기",
        ("sender", true) => "Request from a window that is not allowed.",
        ("main", true) => "The main window is closed.",
        ("symbol", true) => "Invalid symbol.",
        ("id", true) => "Invalid report id.",
        ("missing", true) => "Report not found.",
        ("busy", true) => "At most 2 analyses can run at the same time.",
        ("format", true) => "Export format must be md or html.",
        ("load", true) => "TradingAgents window",
        ("title", true) => " · TradingAgents",
        ("save", true) => "Export report",
        _ => "",
    }
}

pub struct State {
    ctx: Arc<Ctx>,
    win: Mutex<Option<u64>>,
    preset: Mutex<Option<(String, String)>>,
    jobs: Mutex<HashMap<String, super::ai_common::Cancel>>,
    pub engine: Arc<ta::Engine>,
    pub dir: PathBuf,
    test: bool,
}
static STATE: OnceLock<Arc<State>> = OnceLock::new();
pub fn state() -> Option<Arc<State>> {
    STATE.get().cloned()
}

type Alloc = Box<dyn Fn() -> u64 + Send + Sync>;
static ALLOC: OnceLock<Alloc> = OnceLock::new();
/// The host's window id counter (shared with every other window the host creates).
pub fn set_window_alloc(f: Alloc) {
    let _ = ALLOC.set(f);
}
fn alloc_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(9000);
    match ALLOC.get() {
        Some(f) => f(),
        None => NEXT.fetch_add(1, Ordering::SeqCst),
    }
}

/// `new BrowserWindow({...})` options of the TradingAgents window (with frameless.options()).
pub fn window_options(version: &str) -> Value {
    json!({"width": 1280, "height": 860, "minWidth": 900, "minHeight": 620, "title": format!("Penny Chart {version}{}", tw("title")),
        "backgroundColor": "#141414", "titleBarStyle": "hidden", "titleBarOverlay": {"color": "#141414", "symbolColor": "#c1c1c1", "height": 31},
        "webPreferences": {"preload": "preload.cjs", "nodeIntegration": false, "contextIsolation": true, "sandbox": true}})
}

/// Creates the TradingAgents window (`renderer/trading-agents.html`, preload `preload.cjs`) with id `win`.
pub async fn open_window(app: &tauri::AppHandle, win: u64, version: &str) -> Result<(), String> {
    // window_manager (plan 10.7): frameless title strip, pop-ups denied, will-navigate guard (wins "app" guard),
    // safe-load's retries and compatibility dialog
    use super::win_common as wc;
    let _ = version;
    let host = crate::host::host(app).ok_or("no host")?;
    let ctx = host.ctx.clone();
    let mut o = window_options(&ctx.version);
    if let Some(m) = o.as_object_mut() {
        for (k, v) in super::frameless::options("#141414").as_object().cloned().unwrap_or_default() {
            m.insert(k, v);
        }
    }
    wc::create(&ctx, win, &o, json!({"popups": false}));
    super::frameless::attach(&ctx, win, "#141414");
    if super::safe_load::load_page(&ctx, win, "renderer/trading-agents.html", tw("load")).await {
        Ok(())
    } else {
        Err("load".into())
    }
}

impl State {
    fn alive(&self, id: u64) -> bool {
        if self.test {
            return true;
        }
        window(&self.ctx, id).is_some()
    }
    fn win(&self) -> Option<u64> {
        let w = *self.win.lock().unwrap();
        w.filter(|id| self.alive(*id))
    }
    fn send_event(&self, ev: Value) {
        if let Some(w) = self.win() {
            self.ctx.emit(w, "trading-agents:event", vec![crate::ipc::wrap(ev)]);
        }
    }
    /// `open(p)`
    pub async fn open(&self, p: &Value) -> Result<Value, String> {
        if p.is_object() && truthy(p.get("symbol")) {
            let symbol = tpl(p.get("symbol")).to_uppercase();
            if test(r"^[0-9A-Z.^=\-]{1,24}$", &symbol) {
                let name = if truthy(p.get("name")) { crate::jsutil::slice16(&tpl(p.get("name")), 80) } else { String::new() };
                *self.preset.lock().unwrap() = Some((symbol, name));
            }
        }
        if let Some(w) = self.win() {
            bring_up(&self.ctx, w);
            if self.test {
                test_log(json!({"op": "restore"}));
            }
            let preset = self.preset.lock().unwrap().clone();
            if let Some((symbol, name)) = preset {
                self.send_event(json!({"type": "context", "symbol": symbol, "name": name}));
            }
            return Ok(json!(true));
        }
        if self.test {
            test_log(json!({"op": "create", "options": window_options(&self.ctx.version)}));
            *self.win.lock().unwrap() = Some(2);
            return Ok(json!(true));
        }
        let app = self.ctx.app.as_ref().ok_or("no app")?;
        let id = alloc_id();
        match open_window(app, id, &self.ctx.version).await {
            Ok(()) => {
                *self.win.lock().unwrap() = Some(id);
                Ok(json!(true))
            }
            Err(_) => Ok(json!(false)),
        }
    }
    async fn root_eval(&self, code: &str) -> Result<Value, String> {
        if self.test {
            return fake_eval(code);
        }
        let w = main_window(&self.ctx).ok_or("main window closed")?;
        execute_js(&self.ctx, w, code).await
    }
    fn root_alive(&self) -> bool {
        self.test || main_window(&self.ctx).is_some()
    }
    fn valid_id(id: Option<&Value>) -> Result<String, String> {
        let s = if truthy(id) { tpl(id) } else { String::new() };
        if !ta::id_ok(&s) || s.contains("..") {
            return Err(tw("id").into());
        }
        Ok(s)
    }
    fn read_report(&self, id: Option<&Value>) -> Result<Value, String> {
        let id = Self::valid_id(id)?;
        let text = std::fs::read(self.dir.join(format!("{id}.json"))).map_err(|_| tw("missing").to_string())?;
        // fs.readFileSync(..,'utf8'): invalid bytes become U+FFFD; a BOM is kept (JSON.parse then fails)
        let s = String::from_utf8_lossy(&text);
        serde_json::from_str::<Value>(&s).map_err(|_| tw("missing").to_string())
    }
    async fn context(&self) -> Value {
        let language = super::main_locale::language();
        let date = ta::local_date(clock());
        if let Some((symbol, name)) = self.preset.lock().unwrap().take() {
            return json!({"symbol": symbol, "name": name, "date": date, "language": language});
        }
        let mut cur = json!({"symbol": "", "name": ""});
        if self.root_alive() {
            let code = "(()=>{const w=window.grid?.active?.()?.widget;const s=w?.symbol?.()||'';return {symbol:String(s),name:String(w?.name?.()||'')};})()";
            if let Ok(v) = self.root_eval(code).await {
                if truthy(Some(&v)) {
                    cur = v;
                }
            }
        }
        let c = Some(&cur);
        let symbol = if truthy(get(c, "symbol")) { tpl(get(c, "symbol")).to_uppercase() } else { String::new() };
        let name = if truthy(get(c, "name")) { crate::jsutil::slice16(&tpl(get(c, "name")), 80) } else { String::new() };
        json!({"symbol": symbol, "name": name, "date": date, "language": language})
    }
    fn run(self: &Arc<Self>, p: &Value) -> Result<Value, String> {
        let mut jobs = self.jobs.lock().unwrap();
        if jobs.len() >= 2 {
            return Err(tw("busy").into());
        }
        let r = radix36(random());
        let frac = r.split_once('.').map(|x| x.1).unwrap_or("");
        let job_id = format!("ta{}{}", radix36(clock().floor()), crate::jsutil::slice16(frac, 6));
        let opts = ta::normalize_options(p, clock())?;
        let cancel = super::ai_common::Cancel::default();
        jobs.insert(job_id.clone(), cancel.clone());
        drop(jobs);
        let mut input = opts.to_value();
        input["jobId"] = json!(job_id);
        let me = self.clone();
        let id = job_id.clone();
        tokio::spawn(async move {
            let s2 = me.clone();
            let emit: ta::Emit = Arc::new(move |ev| s2.send_event(ev));
            let _ = me.engine.run(&input, emit, cancel).await;
            me.jobs.lock().unwrap().remove(&id);
        });
        Ok(json!({"jobId": job_id}))
    }
    fn cancel(&self, p: &Value) -> Value {
        let id = if truthy(get(Some(p), "jobId")) { tpl(get(Some(p), "jobId")) } else { String::new() };
        match self.jobs.lock().unwrap().get(&id) {
            Some(c) => {
                c.cancel();
                json!({"cancelled": true})
            }
            None => json!({"cancelled": false}),
        }
    }
    fn history(&self) -> Value {
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return json!([]) };
        let names: Vec<String> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".json") && ta::id_ok(&n[..n.len() - 5]))
            .collect();
        let mut rows: Vec<Value> = vec![];
        for n in names {
            let Ok(bytes) = std::fs::read(self.dir.join(&n)) else { continue };
            let Ok(r) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) else { continue };
            if r.is_null() {
                continue; // r.symbol throws
            }
            let rv = Some(&r);
            let f = |k: &str| get(rv, k).cloned().map(crate::ipc::wrap).unwrap_or_else(crate::ipc::undef);
            let name = match get(rv, "name") {
                Some(Value::String(s)) => crate::jsutil::slice16(s, 80),
                _ => String::new(),
            };
            rows.push(obj(vec![
                ("id", json!(n[..n.len() - 5])),
                ("symbol", f("symbol")),
                ("name", json!(name)),
                ("date", f("date")),
                ("createdAt", f("createdAt")),
                ("rating", f("rating")),
                ("engine", f("engine")),
            ]));
        }
        let key = |r: &Value| {
            let c = r.get("createdAt").cloned().map(crate::ipc::unwrap);
            if truthy(c.as_ref()) {
                tpl(c.as_ref())
            } else {
                String::new()
            }
        };
        rows.sort_by(|a, b| {
            let (ka, kb): (Vec<u16>, Vec<u16>) = (key(a).encode_utf16().collect(), key(b).encode_utf16().collect());
            kb.cmp(&ka)
        });
        Value::Array(rows)
    }
    async fn export(&self, win: u64, p: &Value) -> Result<Value, String> {
        let format = get(Some(p), "format").and_then(Value::as_str).filter(|f| *f == "md" || *f == "html").ok_or(tw("format"))?.to_string();
        let report = self.read_report(get(Some(p), "id"))?;
        let rid = tpl(report.get("id"));
        let docs = match &self.ctx.app {
            Some(app) => {
                use tauri::Manager as _;
                app.path().document_dir().unwrap_or_default()
            }
            None => std::env::temp_dir(),
        };
        let owner = self.win().or_else(|| main_window(&self.ctx)).unwrap_or(win);
        let filter = if format == "md" { ("Markdown".to_string(), &["md"][..]) } else { ("HTML".to_string(), &["html"][..]) };
        let d = super::prefs_common::Dialog {
            kind: super::prefs_common::Kind::Save,
            title: tw("save").into(),
            default_path: Some(docs.join(format!("TradingAgents-{rid}.{format}")).to_string_lossy().into_owned()),
            filter: Some(filter),
        };
        let Some(path) = super::prefs_common::show(&self.ctx, owner, d).await else { return Ok(json!({"cancelled": true})) };
        let text = if format == "md" { ta::to_markdown(&report, None) } else { ta::to_html(&report) };
        tokio::fs::write(&path, text).await.map_err(|e| e.to_string())?;
        Ok(json!({"path": path}))
    }
    async fn chart(&self, p: &Value) -> Result<Value, String> {
        let pv = Some(p);
        let symbol = if truthy(get(pv, "symbol")) { tpl(get(pv, "symbol")) } else { String::new() }.to_uppercase();
        if !test(r"^[0-9A-Z.\-]{1,24}$", &symbol) {
            return Err(tw("symbol").into());
        }
        if !self.root_alive() {
            return Err(tw("main").into());
        }
        let mut q = Map::new();
        q.insert("symbol".into(), json!(symbol));
        if let Some(x) = get(pv, "exchange") {
            q.insert("exchange".into(), x.clone());
        }
        let code = format!("window.desktopUI.newTab().then(()=>window.openChartSymbol({}))", stringify(&Value::Object(q), None));
        self.root_eval(&code).await?;
        if self.test {
            test_log(json!({"op": "root-up"}));
        } else if let Some(w) = main_window(&self.ctx) {
            bring_up(&self.ctx, w);
        }
        Ok(json!({"opened": symbol}))
    }
}

/// `app.openalgoTradingAgents.open(p)` for other modules.
pub async fn open(p: &Value) -> Result<Value, String> {
    match state() {
        Some(s) => s.open(p).await,
        None => Err("trading-agents not ready".into()),
    }
}
/// `before-quit`: abort every running analysis.
pub fn cancel_all() {
    if let Some(s) = state() {
        for c in s.jobs.lock().unwrap().values() {
            c.cancel();
        }
    }
}

// ------------------------------------------------------------------ contract-test fakes

fn tstate() -> &'static Mutex<Map<String, Value>> {
    static T: OnceLock<Mutex<Map<String, Value>>> = OnceLock::new();
    T.get_or_init(Default::default)
}
fn test_log(v: Value) {
    let mut t = tstate().lock().unwrap();
    let log = t.entry("log").or_insert(json!([]));
    log.as_array_mut().unwrap().push(v);
}
fn fake_eval(code: &str) -> Result<Value, String> {
    test_log(json!({"op": "eval", "code": code}));
    let t = tstate().lock().unwrap();
    match t.get("eval").and_then(|e| e.get(code)) {
        Some(v) if v.get("throw").is_some() => Err(tpl(v.get("throw"))),
        Some(v) => Ok(v.get("value").cloned().unwrap_or(Value::Null)),
        None => Ok(Value::Null),
    }
}
/// The fake agent-bridge (same behaviour as the test's JS fake): answers come from `script.agents[agent]` in order,
/// else a default text; `{chunks, error, startError, hang}`.
struct FakeBridge {
    hanging: Mutex<HashMap<String, bool>>,
}
fn fake_counter() -> &'static Mutex<HashMap<String, usize>> {
    static C: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    C.get_or_init(Default::default)
}
fn emit_fake(ev: Value) {
    ta::deliver_ai_event(&ev);
}
impl ta::BridgeApi for FakeBridge {
    fn start(&self, p: Value) -> ta::BoxFut<Result<Value, String>> {
        let run_id = tpl(p.get("runId"));
        let mut entry = Map::new();
        for k in ["engine", "model", "effort", "runId", "prompt"] {
            if let Some(v) = p.get(k) {
                entry.insert(k.into(), v.clone());
            }
        }
        test_log(json!({"op": "start", "p": entry}));
        let parts: Vec<&str> = run_id.rsplitn(4, '-').collect();
        let (agent, round) = (parts.get(2).copied().unwrap_or("").to_string(), parts.get(1).copied().unwrap_or("0").to_string());
        let n = {
            let mut c = fake_counter().lock().unwrap();
            let e = c.entry(agent.clone()).or_insert(0);
            *e += 1;
            *e - 1
        };
        let resp = tstate().lock().unwrap().get("script").and_then(|s| s.get("agents")).and_then(|a| a.get(&agent)).and_then(|l| l.get(n)).cloned();
        let resp = resp.unwrap_or_else(|| json!({"chunks": [format!("{agent} round {round} answer {}", n + 1)]}));
        if let Some(e) = resp.get("startError") {
            let e = tpl(Some(e));
            return Box::pin(async move { Err(e) });
        }
        let hang = truthy(resp.get("hang"));
        if hang {
            self.hanging.lock().unwrap().insert(run_id.clone(), true);
        }
        let id = run_id.clone();
        tokio::spawn(async move {
            for c in resp.get("chunks").and_then(Value::as_array).cloned().unwrap_or_default() {
                tokio::task::yield_now().await;
                emit_fake(json!({"runId": id, "type": "text", "text": c}));
            }
            if let Some(e) = resp.get("error") {
                tokio::task::yield_now().await;
                emit_fake(json!({"runId": id, "type": "error", "text": e}));
            }
            if !hang {
                tokio::task::yield_now().await;
                emit_fake(json!({"runId": id, "type": "done", "text": crate::ipc::undef()}));
            }
        });
        Box::pin(async move { Ok(json!({"runId": run_id})) })
    }
    fn cancel(&self, run_id: &str) {
        test_log(json!({"op": "cancel", "runId": run_id}));
        if self.hanging.lock().unwrap().remove(run_id).is_some() {
            let id = run_id.to_string();
            tokio::spawn(async move {
                tokio::task::yield_now().await;
                emit_fake(json!({"runId": id, "type": "error", "text": "cancelled"}));
                emit_fake(json!({"runId": id, "type": "done", "text": crate::ipc::undef()}));
            });
        }
    }
}
/// Fake leaf services of the data adapter (news / financial / main-window answers from `__test:ta:set`).
struct TestServices {
    ctx: Arc<Ctx>,
}
fn fake_call(kind: &str, p: &Value) -> Option<ta::BoxFut<Result<Value, String>>> {
    let t = tstate().lock().unwrap();
    let table = t.get(kind)?.clone();
    drop(t);
    test_log(json!({"op": kind, "p": p}));
    let key = stringify(p, None);
    let v = table.get(&key).cloned().or_else(|| table.get("*").cloned());
    Some(Box::pin(async move {
        match v {
            Some(v) if v.get("throw").is_some() => Err(tpl(v.get("throw"))),
            Some(v) => Ok(v.get("value").cloned().unwrap_or(Value::Null)),
            None => Ok(Value::Null),
        }
    }))
}
impl ta::AppServices for TestServices {
    fn news(&self, p: Value) -> Option<ta::BoxFut<Result<Value, String>>> {
        fake_call("news", &p)
    }
    fn financial(&self, p: Value) -> Option<ta::BoxFut<Result<Value, String>>> {
        fake_call("financial", &p)
    }
    fn eval_root(&self, code: String) -> Option<ta::BoxFut<Result<Value, String>>> {
        if tstate().lock().unwrap().get("noRoot") == Some(&Value::Bool(true)) {
            return None;
        }
        Some(Box::pin(async move { fake_eval(&code) }))
    }
    fn daily(&self, req: Value) -> ta::BoxFut<Result<Value, String>> {
        Box::pin(async move { super::market_data::engine().get_daily(&req).await })
    }
    fn sentiment(&self) -> ta::BoxFut<Result<Value, String>> {
        ta::RealServices { ctx: self.ctx.clone() }.sentiment()
    }
    fn user_data(&self) -> PathBuf {
        self.ctx.user_data.clone()
    }
}
/// `{collected}` or `{throw}` as the fake `data.collect` of `__test:ta:engine`.
struct FakeData {
    v: Value,
}
impl ta::DataSource for FakeData {
    fn collect(&self, _p: ta::CollectReq) -> ta::BoxFut<Result<Value, String>> {
        let v = self.v.clone();
        Box::pin(async move {
            tokio::task::yield_now().await;
            match v.get("throw") {
                Some(e) => Err(tpl(Some(e))),
                None => Ok(v.get("collected").cloned().unwrap_or(Value::Null)),
            }
        })
    }
}
fn fake_bridge() -> Arc<dyn ta::BridgeApi> {
    static B: OnceLock<Arc<FakeBridge>> = OnceLock::new();
    B.get_or_init(|| Arc::new(FakeBridge { hanging: Mutex::new(HashMap::new()) })).clone()
}

fn arg(c: &crate::ipc::Call, i: usize) -> Value {
    crate::ipc::unwrap(c.args.get(i).cloned().unwrap_or(Value::Null))
}

/// `__test:ta:fn` (pure functions of trading-agents.cjs by name)
fn test_fn(name: &str, a: &[Value]) -> Result<Value, String> {
    let s = |i: usize| a.get(i).map(|v| tpl(Some(v))).unwrap_or_default();
    let v = |i: usize| a.get(i).cloned().unwrap_or(Value::Null);
    Ok(match name {
        "normalizeOptions" => ta::normalize_options(&v(0), number(a.get(1)))?.to_value(),
        "extractRating" => ta::extract_rating(&s(0)).map(|x| json!(x)).unwrap_or(Value::Null),
        "section" => {
            let names: Vec<String> = v(1).as_array().map(|l| l.iter().map(|x| tpl(Some(x))).collect()).unwrap_or_default();
            json!(ta::section(&s(0), &names.iter().map(String::as_str).collect::<Vec<_>>()))
        }
        "chartFrames" => ta::chart_frames(a.first()).to_value(),
        "barTable" => json!(ta::bar_table(&ta::Frames::from_value(&v(0)))),
        "extractChart" => {
            let (t, c) = ta::extract_chart(&s(0), &ta::Frames::from_value(&v(1)));
            json!({"text": t, "chart": c})
        }
        "cleanChart" => ta::clean_chart(&v(0), &ta::Frames::from_value(&v(1))).unwrap_or(Value::Null),
        "chartSvg" => json!(ta::chart_svg(&v(0), number(a.get(1)) as i64)),
        "withSvg" => ta::with_svg(&v(0)),
        "marketBlock" => {
            let list = v(1).as_array().cloned().unwrap_or_default();
            let o = v(2);
            let src = get(Some(&o), "source").map(|x| tpl(Some(x))).unwrap_or_default();
            ta::market_block(&s(0), &list, &src, &tpl(get(Some(&o), "date"))).unwrap_or(Value::Null)
        }
        "indicators" => {
            let c: Vec<ta::Candle> = v(0)
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|x| ta::Candle {
                    open: number(x.get("open")),
                    high: number(x.get("high")),
                    low: number(x.get("low")),
                    close: number(x.get("close")),
                    volume: x.get("volume").cloned(),
                    day: String::new(),
                })
                .collect();
            let i = ta::indicators(&c);
            let col = |f: &dyn Fn(&ta::Candle) -> f64| Value::Array(c.iter().map(|x| jnum(f(x))).collect());
            json!({"sma50": ta::series_value(&i.sma50), "sma200": ta::series_value(&i.sma200), "ema10": ta::series_value(&i.ema10),
                "rsi": ta::series_value(&i.rsi), "macd": ta::series_value(&i.macd), "macds": ta::series_value(&i.macds),
                "macdh": ta::series_value(&i.macdh), "boll": ta::series_value(&i.boll), "bollUb": ta::series_value(&i.boll_ub),
                "bollLb": ta::series_value(&i.boll_lb), "atr": ta::series_value(&i.atr), "vwma": ta::series_value(&i.vwma),
                "high": col(&|x| x.high), "low": col(&|x| x.low)})
        }
        "toMarkdown" => {
            let tok = get(a.get(1), "chartToken").filter(|t| truthy(Some(t))).map(|t| tpl(Some(t)));
            json!(ta::to_markdown(&v(0), tok.as_deref()))
        }
        "toHtml" => json!(ta::to_html(&v(0))),
        "markdownHtml" => json!(ta::markdown_html(&s(0))),
        "makeId" => json!(ta::make_id(&s(0), number(a.get(1)))),
        "localDate" => json!(ta::local_date(number(a.get(0)))),
        "fmt" => json!(ta::fmt(Some(number(a.get(0))))),
        "big" => json!(ta::big(number(a.get(0)))),
        "radix36" => json!(radix36(number(a.get(0)))),
        _ => return Err(format!("unknown {name}")),
    })
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let test = test_mode(ctx);
    let dir = ctx.user_data.join("trading-agents");
    let (bridge_get, svc): (Arc<dyn Fn() -> Option<Arc<dyn ta::BridgeApi>> + Send + Sync>, Arc<dyn ta::AppServices>) = if test {
        (Arc::new(|| Some(fake_bridge())), Arc::new(TestServices { ctx: ctx.clone() }))
    } else {
        let c = ctx.clone();
        let b: Arc<dyn ta::BridgeApi> = Arc::new(ta::AppBridge { ctx: c });
        (Arc::new(move || Some(b.clone())), Arc::new(ta::RealServices { ctx: ctx.clone() }))
    };
    let engine = Arc::new(ta::Engine::new(
        Arc::new(ta::BridgeLlm::new(bridge_get.clone())),
        Arc::new(ta::AppData { svc: svc.clone() }),
        Some(dir.clone()),
        Arc::new(clock),
    ));
    let st = STATE
        .get_or_init(|| Arc::new(State { ctx: ctx.clone(), win: Mutex::new(None), preset: Mutex::new(None), jobs: Mutex::new(HashMap::new()), engine, dir, test }))
        .clone();

    const NAMES: [&str; 8] = [
        "trading-agents:open",
        "trading-agents:context",
        "trading-agents:run",
        "trading-agents:cancel",
        "trading-agents:history",
        "trading-agents:load",
        "trading-agents:export",
        "trading-agents:chart",
    ];
    for name in NAMES {
        let st = st.clone();
        r.handle(name, move |c| {
            let st = st.clone();
            async move {
                let raw = arg(&c, 0);
                // `p||{}` (a falsy argument becomes {})
                let p = if truthy(Some(&raw)) { raw } else { json!({}) };
                let allowed = st.win() == Some(c.win) || (main_window(&st.ctx) == Some(c.win) && st.root_alive());
                let r: Result<Value, String> = if !allowed {
                    Err(tw("sender").into())
                } else {
                    match name {
                        "trading-agents:open" => st.open(&p).await,
                        "trading-agents:context" => Ok(st.context().await),
                        "trading-agents:run" => st.run(&p),
                        "trading-agents:cancel" => Ok(st.cancel(&p)),
                        "trading-agents:history" => Ok(st.history()),
                        "trading-agents:load" => st.read_report(get(Some(&p), "id")).map(|r| ta::with_svg(&r)),
                        "trading-agents:export" => st.export(c.win, &p).await,
                        _ => st.chart(&p).await,
                    }
                };
                Ok(envelope(r))
            }
        });
    }

    if !test {
        return;
    }
    // ---- contract-test channels (PENNY_S10_TEST=1, headless only)
    r.handle("__test:ta:set", |c| async move {
        let v = arg(&c, 0);
        let mut t = tstate().lock().unwrap();
        if let Value::Object(m) = v {
            for (k, x) in m {
                if k == "clock" {
                    set_test_clock(x.get("now").and_then(Value::as_f64), x.get("random").and_then(Value::as_f64));
                    continue;
                }
                t.insert(k, x);
            }
        }
        if t.get("resetCounters") == Some(&Value::Bool(true)) {
            fake_counter().lock().unwrap().clear();
            t.remove("resetCounters");
        }
        Ok(Value::Null)
    });
    r.handle("__test:ta:log", |_c| async move {
        let mut t = tstate().lock().unwrap();
        let log = t.insert("log".into(), json!([])).unwrap_or(json!([]));
        Ok(crate::ipc::wrap(log))
    });
    r.handle("__test:ta:fn", |c| async move {
        let name = tpl(c.args.first().map(|v| crate::ipc::unwrap(v.clone())).as_ref());
        let a: Vec<Value> = c.args.iter().skip(1).map(|v| crate::ipc::unwrap(v.clone())).collect();
        Ok(match test_fn(&name, &a) {
            Ok(v) => json!({"ok": true, "value": crate::ipc::wrap(v)}),
            Err(e) => json!({"ok": false, "error": e}),
        })
    });
    // engine run with the fake bridge, fake data, fixed clock: {input, data, now, dir?} -> {result, events}
    let ctx2 = ctx.clone();
    r.handle("__test:ta:engine", move |c| {
        let ctx = ctx2.clone();
        async move {
            let a = arg(&c, 0);
            let now = number(a.get("now"));
            let dir = a.get("dir").and_then(Value::as_str).map(|d| ctx.user_data.join(d));
            let engine = ta::Engine::new(
                Arc::new(ta::BridgeLlm::new(Arc::new(|| Some(fake_bridge())))),
                Arc::new(FakeData { v: a.get("data").cloned().unwrap_or(json!({})) }),
                dir,
                Arc::new(move || now),
            );
            let events: Arc<Mutex<Vec<Value>>> = Default::default();
            let ev2 = events.clone();
            let cancel = super::ai_common::Cancel::default();
            let cancel_on = a.get("cancelOn").cloned();
            let c2 = cancel.clone();
            let emit: ta::Emit = Arc::new(move |ev: Value| {
                // cancel when the named event shows up (`{type, agent}`)
                if let Some(on) = &cancel_on {
                    if ev.get("type") == on.get("type") && (on.get("agent").is_none() || ev.get("agent") == on.get("agent")) {
                        c2.cancel();
                    }
                }
                ev2.lock().unwrap().push(ev);
            });
            let r = engine.run(&a["input"], emit, cancel).await;
            let result = match r {
                Ok(Some(v)) => json!({"report": v}),
                Ok(None) => json!({"report": null}),
                Err(e) => json!({"throw": e}),
            };
            let ev = events.lock().unwrap().clone();
            Ok(crate::ipc::wrap(json!({"result": result, "events": ev})))
        }
    });
    let svc2 = svc.clone();
    r.handle("__test:ta:collect", move |c| {
        let svc = svc2.clone();
        async move {
            let a = arg(&c, 0);
            let p = ta::CollectReq {
                symbol: tpl(a.get("symbol")),
                name: a.get("name").map(|v| tpl(Some(v))).unwrap_or_default(),
                date: tpl(a.get("date")),
                language: a.get("language").map(|v| tpl(Some(v))).unwrap_or_else(|| "ko".into()),
                analysts: a.get("analysts").and_then(Value::as_array).map(|l| l.iter().map(|x| tpl(Some(x))).collect()).unwrap_or_default(),
            };
            let v = ta::AppData { svc }.collect_value(p).await;
            Ok(crate::ipc::wrap(v))
        }
    });
}
