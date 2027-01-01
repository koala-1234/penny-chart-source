//! Port of `registerToss` in `toss-backend.cjs` (API half: toss_api.rs, realtime half: toss_stream.rs): the 59 IPC channels
//! (settings:*, market:*, history:*, alpaca:*, data:*, flow:toss, net:public-ip, app:open-link, window:fullscreen, stream:*,
//! account:*, order:*, macro:series, watch:*), the wiring of the hub library (HistoryDownload, HistoryPrefetch,
//! HistoryCoverage, MinuteGapQueue, RangeDownload, AlpacaHistory, YahooDaily x3, FreeEngine.yahoo_candles, the market-data
//! engine and its coverage fetchers), the timers and the state files (session-calendar.json, shares-cache-v1.json,
//! kospi-top200.json, download-selection.json, watchlist.json). Every channel answers `{ok:true,data}` or
//! `{ok:false,error:{message,status}}` like the JS `handle()` wrapper.
//!
//! Start-up: the JS ran this when the main window was created; here `register` builds the state (history root resolved
//! non-interactively: main.rs runs `history_location::resolve_root` with the first-run dialog before the first window)
//! and `start_timers` is called by `register` in the app. Options = main.cjs (`importPrevious:false`,
//! `autoHistory: !OPENALGO_NO_AUTO_HISTORY`). In the headless harness the options come from `PENNY_TOSS_OPTIONS` (JSON,
//! default `{autoHistory:false, importPrevious:false}`) and no timer runs (`{"timers":true}` turns them on).
//!
//! Host wiring (main.rs / integrator): `toss_stream::attach_window(win)` for the main window and the backtest / strategy
//! lab windows (JS `attachTossWindow`), `toss_stream::window_closed(win)` on close, `toss_stream::set_throttle_impl`
//! (setBackgroundThrottling), `toss_stream::set_keep_alive`, `stop_background()` before quit (`app.openalgoStopBackground`),
//! `set_quitting(true)` when quitting (`app.openalgoBackground.quitting`), `set_watch_changed_hook` (relay-client
//! `watchChanged`). Host functions written here: `show_message_box`, `toggle_fullscreen`, `open_path`, `relaunch`.
//! Module exports for other Rust modules: `toss_api::toss_request`, `toss_api::save_and_verify_credentials`,
//! `history_tools()` (`app.openalgoHistoryTools`), `us_history_source`, `alpaca_daily_candles`, `toss_quotes`,
//! `toss_candles` (`app.penny*`), `accounts`, `orders`, `quotes`, `executions_with`, `aggregate_accounts_with`.
//!
//! Differences / STAGE10-TODO:
//! - `data:inspect-sp500` returns the diagnostics overview without starting the S&P 500 scan (market-regime.mjs and the
//!   compass reads are not in Rust: STAGE10-TODO(data-diagnostics inspect)).
//! - executions / aggregateAccounts take the trade-journal / broker-accounts converters as arguments (batch 10.6:
//!   trade_journal_ipc passes trade_journal::{from_toss, hash}; broker-accounts' fromToss: STAGE10-TODO(broker)).
//! - The watch-list macro repair needs market-widgets CATALOG names; `market_widgets::catalog` is private, so the names
//!   are rebuilt here from the same keys (STAGE10-TODO: make `market_widgets::catalog` pub and use it).
//! - account:accounts / account:orders / order:place / order:cancel go through `order_service()` (desk_services.rs
//!   OrderService, batch 10.6). Orders stay off (3.3.40): place/cancel show the error box and fail with "error".
use super::history_download::{HistoryDownload, Hooks};
use super::history_store::{retention_level, retention_of, Store};
use super::hub_common::{for_ipc, iso, num, parse_date, ApiErr, BoxFut, CandleStore};
use super::main_locale::{l, t};
use super::toss_api::{self as api, js_max, js_min, mock_mode, raw_settings, to_num, truthy};
use super::toss_stream as stream;
use crate::ipc::{Ctx, Router};
use crate::jsutil::{js_num, js_string, slice16};
use futures_util::future::{FutureExt as _, Shared};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

type SF = Shared<BoxFut<Result<Value, ApiErr>>>;
type Cache = Mutex<Vec<(String, f64, SF)>>;

pub struct Opts {
    pub auto_history: bool,
    pub import_previous: bool,
    pub mock_downloads: bool,
    pub timers: bool,
}

pub struct Toss {
    ctx: Arc<Ctx>,
    opts: Opts,
    history_root: String,
    pub store: Arc<Store>,
    hub: Arc<super::hub_store::HubStore>,
    clearing: AtomicBool,
    pub prefetch: Arc<super::history_prefetch::HistoryPrefetch>,
    pub download: Arc<HistoryDownload>,
    pub minute_gaps: Arc<super::minute_gap::MinuteGapQueue>,
    pub alpaca: Arc<super::alpaca_history::AlpacaHistory>,
    yahoo: Arc<super::yahoo_daily::YahooDaily>,
    kr_yahoo: Arc<super::yahoo_daily::YahooDaily>,
    alpaca_daily: Arc<super::yahoo_daily::YahooDaily>,
    pub warmup: Arc<super::history_coverage::HistoryCoverage>,
    pub range: Arc<super::range_download::RangeDownload>,
    diagnostics: super::data_diagnostics::Diagnostics,
    candle_cache: Cache,
    remote_cache: Cache,
    quote_cache: Cache,
    calendar: Mutex<Map<String, Value>>,
    calendar_pending: Mutex<HashMap<String, SF>>,
    shares: Mutex<Option<Map<String, Value>>>,
    shares_gen: std::sync::atomic::AtomicU64,
    kospi_top: Mutex<Vec<String>>,
    user_priority: Mutex<Vec<Value>>,
    symbol_facts: Mutex<Map<String, Value>>,
    facts_running: Mutex<Option<Shared<BoxFut<()>>>>,
    overview_jobs: Mutex<HashMap<String, SF>>,
    public_ip: Mutex<Option<Value>>,
    macro_status: Mutex<Value>,
    macro_running: Mutex<Option<Shared<BoxFut<()>>>>,
    paused_this_run: AtomicBool,
    first_auto: AtomicBool,
    snapshot_busy: AtomicBool,
    window_timers: Mutex<Vec<tokio::task::AbortHandle>>,
    app_timers: Mutex<Vec<tokio::task::AbortHandle>>,
}

static TOSS: OnceLock<Arc<Toss>> = OnceLock::new();
static QUITTING: AtomicBool = AtomicBool::new(false);
type WatchHook = Arc<dyn Fn(Vec<Value>) + Send + Sync>;
static WATCH_HOOK: OnceLock<WatchHook> = OnceLock::new();

/// The module state (built by `register`).
pub fn toss() -> Arc<Toss> {
    TOSS.get().expect("toss-backend not registered").clone()
}
/// `app.openalgoBackground.quitting`
pub fn set_quitting(v: bool) {
    QUITTING.store(v, Ordering::SeqCst);
}
fn quitting() -> bool {
    QUITTING.load(Ordering::SeqCst)
}
/// `app.pennyRelay.watchChanged(items)` (relay-client, not ported yet)
pub fn set_watch_changed_hook(f: WatchHook) {
    let _ = WATCH_HOOK.set(f);
}

// ---------------------------------------------------------------- helpers
fn now() -> f64 {
    api::now()
}
fn sleep(ms: u64) -> BoxFut<()> {
    Box::pin(tokio::time::sleep(Duration::from_millis(ms)))
}
fn shared(f: BoxFut<Result<Value, ApiErr>>) -> SF {
    f.shared()
}
fn e(m: impl Into<String>) -> ApiErr {
    ApiErr::new(m)
}
fn es(m: String) -> ApiErr {
    ApiErr::new(m)
}
fn undef() -> Value {
    crate::ipc::undef()
}
fn g<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.get(k).filter(|x| !crate::ipc::is_undef(x))
}
/// `{...base, k: v, ...}`
fn spread(base: &Value, extra: Vec<(&str, Value)>) -> Value {
    let mut m = match base {
        Value::Object(o) => o.clone(),
        Value::Array(a) => a.iter().enumerate().map(|(i, v)| (i.to_string(), v.clone())).collect(),
        _ => Map::new(),
    };
    for (k, v) in extra {
        m.insert(k.into(), v);
    }
    Value::Object(m)
}
/// /^[0-9A-Z.\-]{1,20}$/ (case-insensitive with `ci`)
fn sym_ok(s: &str, ci: bool) -> bool {
    let n = s.chars().count();
    (1..=20).contains(&n) && s.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-' || c.is_ascii_uppercase() || (ci && c.is_ascii_lowercase()))
}
/// `String(x||'')`
fn str_or_empty(v: Option<&Value>) -> String {
    if truthy(v) {
        js_string(v.unwrap())
    } else {
        String::new()
    }
}
/// JS `String.prototype.trim` (also removes BOM)
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}
fn uniq(v: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    v.into_iter().filter(|s| seen.insert(s.clone())).collect()
}
fn is_us(s: &str) -> bool {
    super::alpaca_history::is_us(s)
}
const KR_WINDOW: f64 = super::minute_gap::WINDOW;
/// `krMinuteKeep(s)` > 0: /^(\d[0-9A-Z]{5}|KOSPI|KOSDAQ)$/
fn kr_minute(s: &str) -> bool {
    let b = s.as_bytes();
    s == "KOSPI" || s == "KOSDAQ" || (b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase()))
}
fn kr_code(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}
fn write_text(file: &std::path::Path, text: &str) -> Result<(), ApiErr> {
    penny_core::user_json::before_replace(file).and_then(|_| std::fs::write(file, text)).map_err(|x| es(x.to_string()))
}
fn write_tmp_rename(file: &std::path::Path, text: &str) -> Result<(), ApiErr> {
    let mut tmp = file.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, text).map_err(|x| es(x.to_string()))?;
    std::fs::rename(&tmp, file).map_err(|x| es(x.to_string()))
}
/// Cache with JS Map semantics (set keeps the first position, delete first key on overflow)
fn cache_get(c: &Cache, key: &str, max_age: f64) -> Option<SF> {
    let n = now();
    c.lock().unwrap().iter().find(|(k, at, _)| k == key && n - at < max_age).map(|x| x.2.clone())
}
fn cache_set(c: &Cache, key: String, f: SF, max: usize) {
    let mut v = c.lock().unwrap();
    match v.iter_mut().find(|x| x.0 == key) {
        Some(x) => {
            x.1 = now();
            x.2 = f;
        }
        None => v.push((key, now(), f)),
    }
    if v.len() > max {
        v.remove(0);
    }
}
fn cache_del(c: &Cache, key: &str) {
    c.lock().unwrap().retain(|x| x.0 != key);
}

/// `JSON.stringify` of an array with `undefined` -> null (cache keys)
fn key_of(parts: Vec<Option<Value>>) -> String {
    Value::Array(parts.into_iter().map(|p| p.filter(|v| !crate::ipc::is_undef(v)).unwrap_or(Value::Null)).collect()).to_string()
}

// ---------------------------------------------------------------- host functions (main.rs / integrator)
/// `dialog.showMessageBox(win, {type, buttons, defaultId, cancelId, title, message, detail})` -> response index.
/// Without an app (harness) Electron's fake had no dialog: the JS threw "dialog.showMessageBox is not a function".
pub async fn show_message_box(ctx: &Ctx, win: Option<u64>, kind: &str, buttons: Vec<String>, cancel_id: usize, title: Option<String>, message: String, detail: Option<String>) -> Result<usize, ApiErr> {
    use tauri::Manager as _;
    use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons, MessageDialogKind, MessageDialogResult};
    let Some(app) = ctx.app.clone() else { return Err(e("dialog.showMessageBox is not a function")) };
    let text = match detail {
        Some(d) if !d.is_empty() => format!("{message}\n\n{d}"),
        _ => message,
    };
    let k = match kind {
        "error" => MessageDialogKind::Error,
        "warning" | "question" => MessageDialogKind::Warning,
        _ => MessageDialogKind::Info,
    };
    let bs = match buttons.len() {
        0 => MessageDialogButtons::Ok,
        1 => MessageDialogButtons::OkCustom(buttons[0].clone()),
        2 => MessageDialogButtons::OkCancelCustom(buttons[0].clone(), buttons[1].clone()),
        _ => MessageDialogButtons::YesNoCancelCustom(buttons[0].clone(), buttons[1].clone(), buttons[2].clone()),
    };
    let r = tokio::task::spawn_blocking(move || {
        let mut d = app.dialog().message(text).kind(k).buttons(bs);
        if let Some(t) = title {
            d = d.title(t);
        }
        if let Some(w) = win.and_then(|w| app.get_webview_window(&crate::wins::label(w))) {
            d = d.parent(&w);
        }
        let res = d.blocking_show_with_result();
        match res {
            MessageDialogResult::Custom(label) => buttons.iter().position(|b| *b == label).unwrap_or(cancel_id),
            MessageDialogResult::Ok | MessageDialogResult::Yes => 0,
            MessageDialogResult::No => 1,
            MessageDialogResult::Cancel => {
                if buttons.len() >= 3 {
                    2
                } else {
                    cancel_id
                }
            }
        }
    })
    .await
    .unwrap_or(cancel_id);
    Ok(r)
}
/// `w.setFullScreen(!w.isFullScreen())` -> new state
pub fn toggle_fullscreen(ctx: &Ctx, win: u64) -> Result<bool, ApiErr> {
    use tauri::Manager as _;
    let Some(app) = &ctx.app else { return Err(e("Cannot read properties of null (reading 'setFullScreen')")) };
    let w = app.get_webview_window(&crate::wins::label(win)).ok_or_else(|| e("Cannot read properties of null (reading 'setFullScreen')"))?;
    let on = !w.is_fullscreen().unwrap_or(false);
    w.set_fullscreen(on).map_err(|x| es(x.to_string()))?;
    Ok(w.is_fullscreen().unwrap_or(on))
}
/// `shell.openPath(dir)` -> error text ('' = opened)
pub fn open_path(ctx: &Ctx, dir: &std::path::Path) -> String {
    use tauri_plugin_opener::OpenerExt as _;
    match &ctx.app {
        Some(app) => app.opener().open_path(dir.to_string_lossy(), None::<&str>).err().map(|x| x.to_string()).unwrap_or_default(),
        None => String::new(),
    }
}
/// `app.relaunch(); app.exit(0)` (history:location-set), through the normal quit order
pub fn relaunch(ctx: &Ctx) {
    if ctx.app.is_some() {
        super::background::restart();
    }
}

// ---------------------------------------------------------------- module exports
/// `app.pennyUsHistorySource()`
pub fn us_history_source() -> String {
    super::market_data::us_history_source(toss().alpaca.configured(), api::secret_stored()).to_string()
}
/// `app.pennyAlpacaDailyCandles(req)`
pub fn alpaca_daily_candles(req: Value) -> BoxFut<Result<Value, ApiErr>> {
    let r = spread(&req, vec![("interval", json!("1d")), ("transient", json!(true))]);
    Box::pin(async move { toss().market_candles(r, true, true).await })
}
/// `app.pennyTossQuotes(symbols)`
pub fn toss_quotes(symbols: Vec<String>) -> BoxFut<Result<Value, ApiErr>> {
    api::toss_request("/api/v1/prices".into(), json!({"query": {"symbols": symbols.join(",")}}))
}
/// `app.pennyTossCandles(req)`
pub fn toss_candles(req: Value) -> BoxFut<Result<Value, ApiErr>> {
    let r = spread(&req, vec![("transient", json!(true))]);
    Box::pin(async move { toss().market_candles(r, true, false).await })
}
/// `app.openalgoHistoryTools[name](args)` (agent bridge): get_history_coverage, download_history, download_status.
pub async fn history_tools(name: &str, args: Value) -> Option<Result<Value, ApiErr>> {
    let t = toss();
    Some(match name {
        "get_history_coverage" => t.coverage_of(&args).await,
        "download_history" => t.range.start(&args),
        "download_status" => Ok(t.range.snapshot()),
        _ => return None,
    })
}
/// returned `quotes(symbol)`
pub async fn quotes(symbol: &str) -> Result<Value, ApiErr> {
    if mock_mode() {
        return Ok(api::mock_snapshot(symbol)["prices"].clone());
    }
    api::toss_request("/api/v1/prices".into(), json!({"query": {"symbols": symbol}})).await
}
/// OrderService.accounts()
pub async fn accounts() -> Result<Value, ApiErr> {
    order_service().accounts().await
}
/// OrderService.orders(accountSeq, status)
pub async fn orders(account_seq: Option<&Value>, status: Option<&Value>) -> Result<Value, ApiErr> {
    order_service().orders(account_seq, status).await
}
/// registerToss's `orders` = `new OrderService({request:tossRequest, settings:rawSettings, audit, confirm})`
/// (desk_services.rs; batch 10.6): account:accounts / account:orders / order:place / order:cancel, account:overview,
/// executions, aggregateAccounts and ai-trading share it (its accounts cache, busy flag and used intents).
/// Built on first use: it needs nothing else of registerToss. Orders stay off (3.3.40, `orders_off` set).
pub fn order_service() -> Arc<super::desk_services::OrderService> {
    use super::desk_services::{OrderHooks, OrderService};
    static S: OnceLock<Arc<OrderService>> = OnceLock::new();
    S.get_or_init(|| {
        OrderService::new(OrderHooks {
            request: Arc::new(|p, o| api::toss_request(p, o.unwrap_or_else(|| json!({})))),
            settings: Arc::new(|| Value::Object(raw_settings())),
            confirm: Arc::new(|order| {
                Box::pin(async move {
                    // headless harness: the scripted fake of desk_services (JS: options.mockConfirm / dialog)
                    match TOSS.get().and_then(|t| t.ctx.app.clone()) {
                        Some(app) => Ok(json!(super::desk_services::toss_confirm_dialog(&app, stream::main_window(), &order).await)),
                        None => Ok(super::desk_services::harness_confirm(order)),
                    }
                })
            }),
            audit: Arc::new(|ev, d| api::audit(ev, d)),
            orders_off: if api::ORDERS_OFF { Some(Arc::new(orders_off)) } else { None },
            locked: Arc::new(super::security::locked),
            now: Arc::new(now),
            uuid: Arc::new(super::sync_common::random_uuid),
        })
    })
    .clone()
}
fn cursor_ok(s: &str) -> bool {
    (1..=4096).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}
/// returned `executions()`: `from_toss(order, account) -> fills` (Err = the TypeError text) and `hash(value) -> id` are
/// trade_journal::{from_toss, hash} (trade_journal_ipc passes them).
pub async fn executions_with(from_toss: &(dyn Fn(&Value, &Value) -> Result<Vec<Value>, String> + Sync), hash: &(dyn Fn(&Value) -> String + Sync)) -> Result<Value, ApiErr> {
    let cfg = raw_settings();
    if truthy(cfg.get("mockMode")) || !truthy(cfg.get("clientId")) || api::decrypt_secret(cfg.get("clientSecretEncrypted").filter(|v| truthy(Some(v)))).is_empty() {
        return Ok(json!([]));
    }
    let mut batches = vec![];
    for a in accounts().await?.as_array().cloned().unwrap_or_default() {
        let no = if truthy(a.get("accountNo")) { a["accountNo"].clone() } else { a.get("accountSeq").cloned().unwrap_or(Value::Null) };
        let nos = js_string(&no);
        let tail: String = nos.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
        let account = json!({"accountId": hash(&json!(["toss", no])), "accountLabel": format!("{}{tail}", l("ui.415a3064f466")), "demo": false});
        let (mut records, mut warnings) = (vec![], vec![]);
        for status in ["OPEN", "CLOSED"] {
            let (mut cursor, mut seen) = (String::new(), std::collections::HashSet::new());
            for page in 0..20 {
                let mut q = json!({"status": status, "limit": 100});
                if !cursor.is_empty() {
                    q["cursor"] = json!(cursor);
                }
                let d = api::toss_request("/api/v1/orders".into(), json!({"account": true, "accountSeq": a.get("accountSeq").cloned().unwrap_or(Value::Null), "query": q})).await?;
                let rows = if d.is_array() { d.clone() } else { d.get("orders").cloned().unwrap_or(Value::Null) };
                let Some(rows) = rows.as_array() else { return Err(e(l("ui.04f507421ca9"))) };
                for o in rows {
                    let fills = from_toss(o, &account).map_err(e)?;
                    let filled = o.get("execution").and_then(|x| x.get("filledQuantity")).filter(|v| truthy(Some(v))).or(o.get("filledQuantity"));
                    if fills.is_empty() && to_num(filled) > 0.0 {
                        warnings.push(json!(l("ui.d465de1d0724")));
                    }
                    records.extend(fills);
                }
                let next = d.get("nextCursor").filter(|v| truthy(Some(v)));
                let Some(next) = next else { break };
                match next.as_str() {
                    Some(n) if cursor_ok(n) && !seen.contains(n) => {
                        seen.insert(n.to_string());
                        cursor = n.to_string();
                    }
                    _ => {
                        warnings.push(json!(l("ui.8ed542c9682a")));
                        break;
                    }
                }
                if page == 19 {
                    warnings.push(json!(l("ui.10bf1d9ad4b4")));
                }
            }
        }
        batches.push(json!({"records": records, "warnings": warnings}));
    }
    Ok(Value::Array(batches))
}
/// returned `aggregateAccounts()`: `from_toss(meta, {sections:{holdings:{data}}})` comes from broker-accounts (batch 10.6).
pub async fn aggregate_accounts_with(from_toss: &(dyn Fn(&Value, &Value) -> Value + Sync)) -> Result<Value, ApiErr> {
    let cfg = raw_settings();
    let (mut accts, mut failures) = (vec![], vec![]);
    if truthy(cfg.get("mockMode")) || !truthy(cfg.get("clientId")) || api::decrypt_secret(cfg.get("clientSecretEncrypted").filter(|v| truthy(Some(v)))).is_empty() {
        return Ok(json!({"accounts": accts, "failures": failures}));
    }
    for meta in accounts().await?.as_array().cloned().unwrap_or_default() {
        match api::toss_request("/api/v1/holdings".into(), json!({"account": true, "accountSeq": meta.get("accountSeq").cloned().unwrap_or(Value::Null)})).await {
            Ok(data) => accts.push(from_toss(&meta, &json!({"sections": {"holdings": {"data": data}}}))),
            Err(_) => {
                let no = js_string(if truthy(meta.get("accountNo")) { &meta["accountNo"] } else { meta.get("accountSeq").unwrap_or(&Value::Null) });
                let tail: String = no.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
                failures.push(json!({"provider": "toss", "error": format!("{}{tail}{}", l("ui.393bef24451d"), l("ui.c7040bc26c17"))}));
            }
        }
    }
    Ok(json!({"accounts": accts, "failures": failures}))
}

/// `app.openalgoStopBackground()`
pub async fn stop_background() {
    let Some(t) = TOSS.get().cloned() else { return };
    for h in t.app_timers.lock().unwrap().drain(..) {
        h.abort();
    }
    for h in t.window_timers.lock().unwrap().drain(..) {
        h.abort();
    }
    t.warmup.stop();
    t.alpaca_daily.stop();
    t.yahoo.stop();
    t.kr_yahoo.stop();
    t.prefetch.stop();
    t.download.pause(t.download.user_paused());
    t.alpaca.pause(false);
    t.download.wait_stopped().await;
    t.alpaca.wait_stopped().await;
    t.yahoo.wait_stopped().await;
    t.kr_yahoo.wait_stopped().await;
    t.alpaca_daily.wait_stopped().await;
    while t.prefetch.running() || t.snapshot_busy.load(Ordering::SeqCst) {
        super::market_data::engine().coverage().flush();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    super::market_data::engine().coverage().flush();
}

// ---------------------------------------------------------------- watch-list catalog names (market-widgets CATALOG)
const CATALOG_NAMES: [(&str, &str); 34] = [
    ("VIX", "=VIX"), ("GOLD", "ui.cf5632c7ab52"), ("SILVER", "ui.38d20ff5c827"), ("COPPER", "ui.7f43f859f32f"), ("OIL", "ui.17d21ee3827f"), ("BRENT", "ui.7679d0e2e6fd"),
    ("US5Y", "ui.4c0174d38048"), ("US10Y", "ui.ea96cf7a3355"), ("US30Y", "ui.b9dd29ee2a33"), ("JP5Y", "ui.b4a1d9e6e276"), ("JP10Y", "ui.7db01cfb1164"), ("JP30Y", "ui.7c587c6685f8"),
    ("KR5Y", "ui.e613eaa3bb51"), ("KR10Y", "ui.5bd185a2a9c4"), ("KR30Y", "ui.ac5bafa5ae58"), ("ES", "macro.ES"), ("NQ", "macro.NQ"), ("RTY", "macro.RTY"), ("YM", "macro.YM"),
    ("DXY", "macro.DXY"), ("USDKRW", "macro.USDKRW"), ("USDJPY", "macro.USDJPY"), ("US2Y", "macro.US2Y"), ("US10Y2Y", "macro.US10Y2Y"), ("NATGAS", "macro.NATGAS"),
    ("BTC", "macro.BTC"), ("ETH", "macro.ETH"), ("SOL", "macro.SOL"), ("NDX", "macro.NDX"), ("XSP", "macro.XSP"), ("USDTWD", "macro.USDTWD"), ("MOVE", "macro.MOVE"),
    ("TA35", "macro.TA35"), ("GB30Y", "macro.GB30Y"),
];
fn watch_catalog(root: &std::path::Path) -> Map<String, Value> {
    let mut o = Map::new();
    for (k, n) in CATALOG_NAMES {
        let name = match n.strip_prefix('=') {
            Some(lit) => lit.to_string(),
            None => l(n),
        };
        o.insert(k.into(), json!({"name": name}));
    }
    let en = super::main_locale::language() == "en";
    if let Some(items) = api::read_json(&root.join("macro-world.json")).and_then(|v| v.get("items").cloned()).and_then(|v| v.as_array().cloned()) {
        for x in items {
            let id = x.get("id").map(js_string).unwrap_or_else(|| "undefined".into());
            if o.contains_key(&id) {
                continue;
            }
            let name = x.get(if en { "en" } else { "ko" }).cloned().unwrap_or(Value::Null);
            o.insert(id, if name.is_null() { json!({}) } else { json!({"name": name}) });
        }
    }
    o
}

// ---------------------------------------------------------------- the module
fn build(ctx: &Arc<Ctx>, opts: Opts) -> Arc<Toss> {
    let user = ctx.user_data.clone();
    let user_s = user.to_string_lossy().into_owned();
    api::set_user_data(user.clone());
    stream::init(ctx);
    if opts.import_previous {
        api::copy_previous_settings();
        api::import_previous_credentials();
    }
    let engine = super::market_data::init(&user);
    let root = super::history_location::resolve_root(None, &user_s, false, None).unwrap_or_else(|_| user_s.clone());
    let store = engine.stores.use_main_root(std::path::Path::new(&root));
    store.set_retention(json!(super::history_location::read_retention(&user_s)));
    {
        let s2 = Arc::downgrade(&store);
        store.set_minute_keep_ms(Some(Arc::new(move |sym: &str| {
            if !kr_minute(sym) {
                return 0.0;
            }
            let r = s2.upgrade().map(|s| s.retention()).unwrap_or(json!(1));
            to_num(retention_of(&r).get("krMinuteDays")) * 86400000.0
        })));
    }
    let hub = super::hub_store::HubStore::new(store.clone());
    let req_fn: super::history_download::ReqFn = Arc::new(|req| Box::pin(async move { toss().real_candles(req, true).await }));
    let live_creds: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| !mock_mode());
    let prefetch = super::history_prefetch::HistoryPrefetch::new(req_fn.clone(), live_creds.clone(), Hooks::real_sleep());
    let mock_dl = opts.mock_downloads;
    let download_req: super::history_download::ReqFn = if mock_dl {
        Arc::new(|req| {
            Box::pin(async move {
                let t = toss();
                let r = t.market_candles(req.clone(), false, true).await?;
                let adj = if api::nullish(req.get("adjusted")) { json!(true) } else { req["adjusted"].clone() };
                t.store.merge(&spread(&req, vec![("adjusted", adj)]), &r).await.map_err(es)?;
                Ok(r)
            })
        })
    } else {
        req_fn.clone()
    };
    let st = store.clone();
    let stored: super::history_download::ReqFn = Arc::new(move |req| {
        let st = st.clone();
        Box::pin(async move { st.read(&spread(&req, vec![("adjusted", json!(true)), ("limit", json!(200))])).await.map_err(es) })
    });
    let st = store.clone();
    let has_stored: super::history_download::HasStoredFn = Arc::new(move |t| {
        let st = st.clone();
        Box::pin(async move {
            let sym = t.get("symbol").cloned().unwrap_or(Value::Null);
            if t.get("interval").and_then(|v| v.as_str()) == Some("1d") {
                let r = st.read(&json!({"symbol": sym, "interval": "1d", "limit": 1})).await.map_err(es)?;
                return Ok(r["candles"].as_array().is_some_and(|a| !a.is_empty()));
            }
            let roll = st.read_rollup(&json!({"symbol": sym, "interval": "15m", "limit": 1})).await.map_err(es)?;
            if roll.as_array().is_some_and(|a| !a.is_empty()) {
                return Ok(true);
            }
            let r = st.read(&json!({"symbol": sym, "interval": "1m", "limit": 1})).await.map_err(es)?;
            Ok(r["candles"].as_array().is_some_and(|a| !a.is_empty()))
        })
    });
    let ensure: Option<super::history_download::EnsureFn> = if mock_dl { None } else { Some(Arc::new(|req, o| Box::pin(async move { super::market_data::engine().ensure(req, Some(o)).await }))) };
    let dl_creds: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || mock_dl || !mock_mode());
    let download = HistoryDownload::new(Some(user.join("history-download.json")), Hooks { request: download_req, has_credentials: dl_creds, stored: Some(stored), has_stored: Some(has_stored), ensure, sleep: Hooks::real_sleep(), now: Arc::new(now) })
        .unwrap_or_else(|_| HistoryDownload::new(None, Hooks { request: req_fn.clone(), has_credentials: live_creds.clone(), stored: None, has_stored: None, ensure: None, sleep: Hooks::real_sleep(), now: Arc::new(now) }).expect("history download"));
    *download.skip_minute.lock().unwrap() = Some(Arc::new(|t: &Map<String, Value>| kr_minute(&str_or_empty(t.get("symbol")))));
    // minute-gap queue
    let fill: super::minute_gap::FillFn = Arc::new(|symbol: String, o: super::minute_gap::FillOpts| {
        Box::pin(async move {
            let urgent = o.urgent;
            let sym2 = symbol.clone();
            let since = super::minute_gap::since_for(o.through, o.from, now());
            super::minute_gap::fill_minute_gap(super::minute_gap::FillArgs {
                symbol,
                request: Arc::new(|req| Box::pin(async move { toss().real_candles(req, true).await })),
                since,
                background: !urgent,
                max_pages: 400.0,
                cancelled: o.cancelled,
                on_page: Arc::new(move |p: Value| {
                    let t = toss();
                    *t.minute_gaps.progress.lock().unwrap() = p.clone();
                    let pages = to_num(p.get("pages"));
                    if urgent && (pages == 20.0 || pages == 60.0) {
                        let (s, oldest) = (sym2.clone(), parse_date(p.get("oldest").and_then(|v| v.as_str()).unwrap_or("")));
                        tokio::spawn(async move {
                            let _ = toss().store.flush_rollups().await;
                            stream::send_windows("market:minute-filled", json!({"symbol": s, "partial": true, "span": num(now() - oldest)}));
                        });
                    }
                }),
            })
            .await
        })
    });
    let enabled: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| {
        let t = toss();
        !t.clearing.load(Ordering::SeqCst) && !mock_mode() && api::secret_stored()
    });
    let on_done: super::minute_gap::DoneFn = Arc::new(|r: Value| {
        Box::pin(async move {
            if !truthy(r.get("rows")) {
                return;
            }
            let _ = toss().store.flush_rollups().await;
            let span = if truthy(r.get("span")) { r["span"].clone() } else { json!(0) };
            stream::send_windows("market:minute-filled", json!({"symbol": r.get("symbol").cloned().unwrap_or(undef()), "rows": r["rows"], "pages": r.get("pages").cloned().unwrap_or(undef()), "reached": r.get("reached").cloned().unwrap_or(undef()), "span": span}));
        })
    });
    let minute_gaps = super::minute_gap::MinuteGapQueue::new(fill, enabled, on_done, Some(user.join("minute-gap.json")), Arc::new(now));
    // daily collectors
    let yahoo_engine = super::free_engine::FreeEngine::new(&json!({}), None, None);
    let coverage = engine.coverage();
    coverage.set_us_source(Some(Arc::new(|_s: &str| Some(us_history_source()))));
    let ye = yahoo_engine.clone();
    let yahoo_fetch: super::market_data_coverage::Fetcher = Arc::new(move |symbol: String, o: Value, _c| {
        let ye = ye.clone();
        Box::pin(async move {
            if is_us(&symbol) && us_history_source() != "yahoo" {
                return Ok(json!([]));
            }
            let range = super::free_engine::YahooRange { range: o.get("range").and_then(|v| v.as_str()).map(String::from), period1: o.get("period1").and_then(|v| v.as_f64()), period2: o.get("period2").and_then(|v| v.as_f64()) };
            ye.yahoo_candles(&symbol, false, range).await.map(Value::Array).map_err(|x| ApiErr { message: x.message.clone(), status: x.status.unwrap_or(0) as f64, ..Default::default() })
        })
    });
    coverage.set_fetcher("yahoo", yahoo_fetch.clone());
    coverage.set_fetcher("alpaca", Arc::new(|symbol: String, o: Value, c| Box::pin(async move { toss().alpaca.daily_candles(&symbol, &o, Some(c)).await })));
    coverage.set_fetcher(
        "toss",
        Arc::new(|_s: String, req: Value, _c| {
            Box::pin(async move { toss().real_candles(spread(&req, vec![("interval", json!("1d")), ("adjusted", json!(true)), ("transient", json!(true)), ("background", json!(true))]), false).await })
        }),
    );
    let auto = opts.auto_history;
    let yahoo_store: Arc<dyn CandleStore> = super::hub_store::HubStore::new(engine.stores.yahoo());
    let yd = |store: Arc<dyn CandleStore>, file: &str, fetch: super::yahoo_daily::FetchDaily, ensure: Option<super::yahoo_daily::EnsureDaily>, accept: Arc<dyn Fn(&str) -> bool + Send + Sync>| {
        super::yahoo_daily::YahooDaily::new(super::yahoo_daily::Options { dir: user.clone(), store, fetch_daily: fetch, ensure, now: Arc::new(now), sleep: Hooks::real_sleep(), auto_enabled: auto, state_file: file.into(), accept })
    };
    let yfetch = yahoo_fetch.clone();
    let yahoo_fetch_daily: super::yahoo_daily::FetchDaily = Arc::new(move |s, o, c| yfetch(s, o, c));
    let yahoo = yd(yahoo_store, "yahoo-daily.json", yahoo_fetch_daily, Some(Arc::new(|req, o| Box::pin(async move { super::market_data::engine().ensure(req, Some(o)).await }))), Arc::new(super::yahoo_daily::accept_us));
    let ye = yahoo_engine.clone();
    let kr_fetch: super::yahoo_daily::FetchDaily = Arc::new(move |symbol: String, o: Value, _c| {
        let ye = ye.clone();
        Box::pin(async move {
            let range = super::free_engine::YahooRange { range: o.get("range").and_then(|v| v.as_str()).map(String::from), period1: o.get("period1").and_then(|v| v.as_f64()), period2: o.get("period2").and_then(|v| v.as_f64()) };
            ye.yahoo_candles(&symbol, false, range).await.map(Value::Array).map_err(|x| ApiErr { message: x.message.clone(), status: x.status.unwrap_or(0) as f64, ..Default::default() })
        })
    });
    let kr_yahoo = yd(super::hub_store::HubStore::new(engine.stores.broker("yahoo-kr-daily")), "yahoo-kr-daily.json", kr_fetch, None, Arc::new(kr_code));
    let afetch: super::yahoo_daily::FetchDaily = Arc::new(|symbol: String, o: Value, c| Box::pin(async move { toss().alpaca.daily_candles(&symbol, &o, Some(c)).await }));
    let alpaca_daily = yd(
        super::hub_store::HubStore::new(engine.stores.alpaca()),
        "alpaca-daily.json",
        afetch,
        Some(Arc::new(|req, o| {
            Box::pin(async move {
                let c = super::market_data::engine().coverage();
                c.ensure(req, Some(o), false).await
            })
        })),
        Arc::new(super::yahoo_daily::accept_us),
    );
    let hub_dyn: Arc<dyn CandleStore> = hub.clone();
    let alpaca = super::alpaca_history::AlpacaHistory::new(user.clone(), hub_dyn.clone(), Arc::new(now), Hooks::real_sleep());
    *alpaca.depth_months.lock().unwrap() = Some(to_num(retention_of(&store.retention()).get("quarterMonths")));
    let warmup = super::history_coverage::HistoryCoverage::new(super::history_coverage::Options {
        store: hub_dyn.clone(),
        file: Some(user.join("history-coverage.json")),
        toss: req_fn.clone(),
        alpaca: Some(alpaca.clone()),
        enabled: Arc::new(move || auto && !toss().clearing.load(Ordering::SeqCst) && !mock_mode() && !quitting()),
        on_change: Arc::new(|symbol: String| stream::send_windows("market:minute-filled", json!({"symbol": symbol, "span": 30.0 * 86400000.0}))),
        now: Arc::new(now),
        sleep: Hooks::real_sleep(),
    });
    let range = super::range_download::RangeDownload::new(hub_dyn, alpaca.clone(), req_fn.clone(), Arc::new(now));
    let calendar = match api::read_json(&user.join("session-calendar.json")) {
        Some(Value::Object(o)) => o,
        _ => Map::new(),
    };
    let kospi_top = api::read_json(&user.join("kospi-top200.json")).and_then(|v| v.get("symbols").and_then(|s| s.as_array().cloned())).map(|a| a.iter().map(js_string).collect()).unwrap_or_default();
    Arc::new(Toss {
        ctx: ctx.clone(),
        opts,
        history_root: root,
        store,
        hub,
        clearing: AtomicBool::new(false),
        prefetch,
        download,
        minute_gaps,
        alpaca,
        yahoo,
        kr_yahoo,
        alpaca_daily,
        warmup,
        range,
        diagnostics: super::data_diagnostics::Diagnostics::new(&ctx.root),
        candle_cache: Mutex::new(vec![]),
        remote_cache: Mutex::new(vec![]),
        quote_cache: Mutex::new(vec![]),
        calendar: Mutex::new(calendar),
        calendar_pending: Mutex::new(HashMap::new()),
        shares: Mutex::new(None),
        shares_gen: Default::default(),
        kospi_top: Mutex::new(kospi_top),
        user_priority: Mutex::new(vec![]),
        symbol_facts: Mutex::new(json!({"status": "idle", "total": 0, "checked": 0, "known": 0, "failed": 0, "at": 0}).as_object().cloned().unwrap()),
        facts_running: Mutex::new(None),
        overview_jobs: Mutex::new(HashMap::new()),
        public_ip: Mutex::new(None),
        macro_status: Mutex::new(Value::Null),
        macro_running: Mutex::new(None),
        paused_this_run: AtomicBool::new(false),
        first_auto: AtomicBool::new(true),
        snapshot_busy: AtomicBool::new(false),
        window_timers: Mutex::new(vec![]),
        app_timers: Mutex::new(vec![]),
    })
}

impl Toss {
    fn clearing(&self) -> bool {
        self.clearing.load(Ordering::SeqCst)
    }
    fn data_dir(&self) -> PathBuf {
        api::data_dir()
    }
    fn us_source(&self) -> String {
        super::market_data::us_history_source(self.alpaca.configured(), api::secret_stored()).to_string()
    }

    /// `marketCandles(req, {live, routeDaily})`
    pub fn market_candles(self: &Arc<Self>, req: Value, live: bool, route_daily: bool) -> BoxFut<Result<Value, ApiErr>> {
        let me = self.clone();
        Box::pin(async move { me.market_candles_inner(req, live, route_daily).await })
    }
    /// `market_candles` for everything that writes what it gets into the bar store (downloads, daily coverage, minute gaps):
    /// invented mock candles are never returned, mock mode is an error. Difference from the JS, where these paths pass
    /// mock candles on and the store keeps them.
    fn real_candles(self: &Arc<Self>, req: Value, route_daily: bool) -> BoxFut<Result<Value, ApiErr>> {
        if mock_mode() {
            return Box::pin(async { Err(ApiErr::status("MOCK_MODE", 299.0)) });
        }
        // live: mock_mode() is not asked again (toss_request refuses by itself in mock mode)
        self.market_candles(req, true, route_daily)
    }
    async fn market_candles_inner(self: &Arc<Self>, req: Value, live: bool, route_daily: bool) -> Result<Value, ApiErr> {
        let interval = if req.get("interval").and_then(|v| v.as_str()) == Some("1d") { "1d" } else { "1m" };
        let sym_v = g(&req, "symbol").cloned();
        let symbol = sym_v.as_ref().map(js_string).unwrap_or_else(|| "undefined".into());
        let count_raw = if truthy(req.get("count")) { to_num(req.get("count")) } else { 200.0 };
        let count = js_max(1.0, js_min(count_raw, 200.0));
        if mock_mode() && !live {
            let iv = if truthy(req.get("interval")) { js_string(&req["interval"]) } else { "1m".into() };
            return api::generate_mock_candles(&symbol, &iv, count, g(&req, "before"));
        }
        let adjusted = if api::nullish(req.get("adjusted")) { json!(true) } else { req["adjusted"].clone() };
        if route_daily && interval == "1d" && is_us(&str_or_empty(sym_v.as_ref())) && self.alpaca.configured() {
            let c2 = { let c = to_num(req.get("count")); if c.is_nan() || c == 0.0 { 200.0 } else { c } };
            let count = js_max(1.0, js_min(c2, 200.0));
            let before = g(&req, "before").filter(|v| truthy(Some(v)));
            let mut o = Map::new();
            o.insert("period2".into(), match before {
                Some(b) => num(parse_date(&js_string(b)) / 1000.0),
                None => undef(),
            });
            o.insert("count".into(), num(count + 1.0));
            o.insert("adjusted".into(), adjusted.clone());
            o.insert("foreground".into(), json!(!truthy(req.get("background"))));
            let page = self.alpaca.daily_candles(&symbol, &Value::Object(o), None).await?;
            let page = page.as_array().cloned().unwrap_or_default();
            let n = count as usize;
            let candles: Vec<Value> = page[page.len().saturating_sub(n)..].to_vec();
            let next = if page.len() as f64 > count { json!(iso(parse_date(candles[0]["timestamp"].as_str().unwrap_or("")) - 1.0)) } else { Value::Null };
            let mut result = json!({"candles": candles, "source": "alpaca", "nextBefore": next});
            if !truthy(req.get("transient")) && !self.clearing() && !result["candles"].as_array().unwrap().is_empty() {
                let st = super::market_data::engine().stores.alpaca();
                match st.merge(&json!({"symbol": sym_v.clone().unwrap_or(Value::Null), "interval": interval, "adjusted": adjusted}), &result).await {
                    Err(x) => {
                        if truthy(req.get("requirePersist")) {
                            return Err(es(x));
                        }
                        return Ok(spread(&result, vec![("cacheWriteFailed", json!(true))]));
                    }
                    Ok(saved) => {
                        result["historyReset"] = saved.get("reset").cloned().unwrap_or(undef());
                        result["historyRevision"] = saved.get("revision").cloned().unwrap_or(undef());
                    }
                }
            }
            return Ok(result);
        }
        let api_path = if symbol == "KOSPI" || symbol == "KOSDAQ" { format!("/api/v1/market-indicators/{symbol}/candles") } else { "/api/v1/candles".into() };
        let mut q = Map::new();
        q.insert("symbol".into(), sym_v.clone().unwrap_or(undef()));
        q.insert("interval".into(), json!(interval));
        q.insert("count".into(), if count.is_nan() { json!("NaN") } else { num(count) });
        q.insert("before".into(), g(&req, "before").cloned().unwrap_or(undef()));
        q.insert("adjusted".into(), adjusted.clone());
        let result = api::toss_request(api_path, json!({"background": truthy(req.get("background")), "query": q})).await?;
        if truthy(req.get("transient")) {
            return Ok(result);
        }
        if self.clearing() {
            if truthy(req.get("requirePersist")) {
                return Err(e(l("ui.7659cc6c2a9d")));
            }
            return Ok(result);
        }
        let mreq = spread(&req, vec![("interval", json!(interval)), ("adjusted", adjusted)]);
        match self.store.merge(&mreq, &result).await {
            Ok(stored) => {
                if truthy(stored.get("reset")) && req.get("adjusted") != Some(&json!(false)) {
                    self.download.invalidate(&symbol, interval, stored.get("revision").cloned().unwrap_or(Value::Null), self.opts.auto_history);
                }
                let gv = |k: &str| stored.get(k).cloned().unwrap_or(undef());
                Ok(spread(&result, vec![("historyReset", gv("reset")), ("historyRevision", gv("revision")), ("dataIssues", gv("invalidCandles")), ("newDataIssues", gv("newIssues"))]))
            }
            Err(x) => {
                if truthy(req.get("requirePersist")) {
                    return Err(es(format!("{}{x}", l("ui.6548eb678916"))));
                }
                Ok(spread(&result, vec![("cacheWriteFailed", json!(true))]))
            }
        }
    }

    // ---- selection
    fn normalize_selection(&self, s: Option<&Value>) -> Result<Value, ApiErr> {
        let packs = super::history_packs::packs();
        let ids: Vec<String> = packs.iter().map(|p| js_string(&p["id"])).collect();
        let iv_src = s.and_then(|s| s.get("intervals")).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(["1d", "1m"]));
        let has = |v: &Value, i: &str| -> Result<bool, ApiErr> {
            match v {
                Value::Array(a) => Ok(a.iter().any(|x| x.as_str() == Some(i))),
                Value::String(s) => Ok(s.contains(i)),
                _ => Err(e("((intermediate value) || [\"1d\",\"1m\"]).includes is not a function")),
            }
        };
        let mut intervals = vec![];
        for i in ["1d", "1m"] {
            if has(&iv_src, i)? {
                intervals.push(i);
            }
        }
        let pk_src = s.and_then(|s| s.get("packs")).filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| json!(ids));
        let Value::Array(pk) = pk_src else { return Err(e("((intermediate value) || [(...ids)]).filter is not a function")) };
        let sel_packs = uniq(pk.iter().filter_map(|x| x.as_str()).filter(|id| ids.iter().any(|i| i == id)).map(String::from).collect());
        let macro_on = s.and_then(|s| s.get("macro")) != Some(&json!(false));
        Ok(json!({"packs": sel_packs, "intervals": if intervals.is_empty() { vec!["1d"] } else { intervals }, "macro": macro_on}))
    }
    fn selection_file(&self) -> PathBuf {
        self.data_dir().join("download-selection.json")
    }
    fn read_selection(&self) -> Value {
        let f = penny_core::user_json::read(&self.selection_file());
        match f {
            Some(v) => self.normalize_selection(if v.is_null() { None } else { Some(&v) }).unwrap_or_else(|_| self.normalize_selection(None).unwrap()),
            None => self.normalize_selection(None).unwrap(),
        }
    }
    fn sel_has(sel: &Value, k: &str, v: &str) -> bool {
        sel[k].as_array().is_some_and(|a| a.iter().any(|x| x.as_str() == Some(v)))
    }
    fn selection_job(&self, sel: &Value) -> Value {
        let packs: Vec<&Value> = super::history_packs::packs().iter().filter(|p| Self::sel_has(sel, "packs", p["id"].as_str().unwrap_or(""))).collect();
        let symbols: Vec<String> = packs.iter().flat_map(|p| super::history_packs::symbols_of(p)).collect();
        let names: Vec<String> = packs.iter().map(|p| js_string(&p["name"])).collect();
        let label = if names.join(" + ").is_empty() { l("ui.6f5e091d530c") } else { names.join(" + ") };
        json!({"symbols": symbols, "intervals": sel["intervals"], "label": label, "sources": packs.iter().map(|p| super::history_packs::without_symbols(p)).collect::<Vec<_>>()})
    }
    fn job_symbols(job: &Value) -> Vec<String> {
        job["symbols"].as_array().map(|a| a.iter().map(js_string).collect()).unwrap_or_default()
    }
    fn kr_key_configured(&self) -> bool {
        if api::secret_stored() {
            return true;
        }
        let Some(d) = penny_core::user_json::read(&self.ctx.user_data.join("broker-settings.json")) else { return false };
        let p = d.get("profiles").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!({}));
        ["kis", "kiwoom", "ls", "meritz", "kb"].iter().any(|id| {
            let x = p.get(*id);
            truthy(x.and_then(|x| x.get("appKey"))) && truthy(x.and_then(|x| x.get("appSecret"))) && !truthy(x.and_then(|x| x.get("demo")))
        }) || p.get("daishin").and_then(|d| d.get("enabled")) == Some(&json!(true))
    }
    fn external_daily_exclusions(&self, job: &Value) -> Vec<String> {
        let src = self.us_source();
        if src == "alpaca" || (src == "yahoo" && self.yahoo.enabled() && self.opts.auto_history) {
            Self::job_symbols(job).into_iter().filter(|s| is_us(s)).map(|s| format!("1d|{s}")).collect()
        } else {
            vec![]
        }
    }
    /// `syncYahoo(sel)`
    fn sync_yahoo(&self, sel: Option<Value>) -> Value {
        let sel = sel.unwrap_or_else(|| self.read_selection());
        if self.clearing() || quitting() {
            return self.yahoo.snapshot();
        }
        let daily = Self::sel_has(&sel, "intervals", "1d") && sel["packs"].as_array().is_some_and(|a| !a.is_empty());
        let source = self.us_source();
        let job = self.selection_job(&sel);
        let symbols: Vec<String> = if daily { Self::job_symbols(&job).into_iter().filter(|s| is_us(s)).collect() } else { vec![] };
        let us: Vec<String> = if symbols.is_empty() { vec![] } else { uniq(["SPY", "QQQ", "IWM"].iter().map(|s| s.to_string()).chain(symbols).collect()) };
        self.alpaca_daily.start(if source == "alpaca" && !self.alpaca.user_paused() { &us } else { &[] });
        let kr: Vec<String> = if daily && !self.kr_key_configured() { Self::job_symbols(&job).into_iter().filter(|s| kr_code(s)).collect() } else { vec![] };
        self.kr_yahoo.start(&kr);
        let y: Vec<String> = if daily { ["KOSPI".to_string(), "KOSDAQ".to_string()].into_iter().chain(if source == "yahoo" { us } else { vec![] }).collect() } else { vec![] };
        self.yahoo.start(&y)
    }
    /// `applyJobs(sel)`
    fn apply_jobs(&self, sel: &Value) -> Result<Value, ApiErr> {
        let job = self.selection_job(sel);
        let us: Vec<String> = if self.alpaca.configured() && Self::sel_has(sel, "intervals", "1m") { uniq(Self::job_symbols(&job).into_iter().filter(|s| is_us(s)).collect()) } else { vec![] };
        if !us.is_empty() {
            self.alpaca.update(&us);
        } else {
            self.alpaca.pause(false);
        }
        self.sync_yahoo(Some(sel.clone()));
        if mock_mode() && !self.opts.mock_downloads {
            return Ok(self.download.snapshot());
        }
        let mut exclude: Vec<String> = us.iter().map(|s| format!("1m|{s}")).collect();
        exclude.extend(self.external_daily_exclusions(&job));
        self.download.update(&spread(&job, vec![("exclude", json!(exclude))])).map_err(es)
    }
    fn kr_minute_symbols(&self) -> Vec<String> {
        uniq(self.download.task_list().iter().filter(|t| t.get("interval").and_then(|v| v.as_str()) == Some("1m")).map(|t| str_or_empty(t.get("symbol"))).filter(|s| kr_minute(s)).collect())
    }
    /// `queueKrMinutes()`
    fn queue_kr_minutes(&self) -> f64 {
        if !self.opts.auto_history {
            return 0.0;
        }
        let mut list: Vec<Value> = self.download.priority_list().into_iter().map(Value::String).collect();
        list.extend(self.kr_minute_symbols().into_iter().map(Value::String));
        let list: Vec<Value> = list.into_iter().filter(|s| kr_minute(&js_string(s))).collect();
        self.minute_gaps.add(&list, false, 6.0 * 3600000.0)
    }
    fn refresh_macro_history(self: &Arc<Self>) {
        let mut r = self.macro_running.lock().unwrap();
        if r.is_some() {
            return;
        }
        *self.macro_status.lock().unwrap() = json!({"running": true, "at": num(now())});
        let me = self.clone();
        let f: BoxFut<()> = Box::pin(async move {
            let res = super::desk_services::download_macro_history(&me.data_dir()).await;
            *me.macro_status.lock().unwrap() = res;
            *me.macro_running.lock().unwrap() = None;
        });
        let s = f.shared();
        *r = Some(s.clone());
        drop(r);
        tokio::spawn(s);
    }
    /// `automaticHistory()`
    async fn automatic_history(self: &Arc<Self>) {
        if quitting() || !self.opts.auto_history || self.clearing() {
            return;
        }
        if self.first_auto.swap(false, Ordering::SeqCst) {
            if self.download.user_paused() {
                self.download.set_user_paused(false);
                let _ = self.download.save();
            }
            if self.alpaca.user_paused() {
                self.alpaca.set_user_paused(false);
            }
        }
        let sel = self.read_selection();
        let job = self.selection_job(&sel);
        let us: Vec<String> = if self.alpaca.configured() && Self::sel_has(&sel, "intervals", "1m") { uniq(Self::job_symbols(&job).into_iter().filter(|s| is_us(s)).collect()) } else { vec![] };
        if !us.is_empty() && !self.alpaca.user_paused() {
            self.alpaca.update(&us);
        }
        self.sync_yahoo(Some(sel.clone()));
        if !mock_mode() && !self.download.user_paused() {
            if self.download.running() {
                self.download.pause(false);
            }
            self.download.wait_stopped().await;
            self.download.repair_missing().await;
            let mut exclude: Vec<String> = us.iter().map(|s| format!("1m|{s}")).collect();
            exclude.extend(self.external_daily_exclusions(&job));
            if let Err(x) = self.download.update(&spread(&job, vec![("exclude", json!(exclude))])) {
                crate::host::log(&format!("{}{x}", l("ui.5526a514d6ed")));
            }
            if Self::sel_has(&sel, "packs", "sp500") && Self::sel_has(&sel, "intervals", "1d") {
                if let Some(p) = super::history_packs::pack("sp500") {
                    self.download.schedule_daily_refresh(&super::history_packs::symbols_of(p));
                }
            }
        }
        if truthy(sel.get("macro")) && !mock_mode() {
            self.refresh_macro_history();
        }
    }
    async fn upkeep(self: &Arc<Self>) {
        let pause40: super::history_store::Pause = Arc::new(|| sleep(40));
        let r = self.store.backfill_rollups(Some(pause40.clone())).await;
        crate::host::log(&format!("rollups built {}", js_string(&r["built"])));
        let keep: super::history_store::Keep = Arc::new(|_, _| false);
        match self.store.compact_minutes(super::history_store::CompactOpts { keep: Some(keep), pause: Some(pause40), now: None, symbols: None }).await {
            Ok(r) => crate::host::log(&format!("compacted {r}")),
            Err(x) => {
                crate::host::log(&format!("history upkeep: {x}"));
                return;
            }
        }
        let r = self.store.sweep_orphans(None, None, Some(Arc::new(|| sleep(10)))).await;
        crate::host::log(&format!("orphans removed {r}"));
    }

    // ---- shares / facts
    fn shares_file(&self) -> PathBuf {
        self.ctx.user_data.join("shares-cache-v1.json")
    }
    fn shares_load(&self) {
        let mut s = self.shares.lock().unwrap();
        if s.is_none() {
            *s = Some(match api::read_json(&self.shares_file()) {
                Some(Value::Object(o)) => o,
                _ => Map::new(),
            });
        }
    }
    fn shares_persist(self: &Arc<Self>) {
        let gen = self.shares_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            if me.shares_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            let text = api::compact(&Value::Object(me.shares.lock().unwrap().clone().unwrap_or_default()));
            let _ = write_tmp_rename(&me.shares_file(), &text);
        });
    }
    /// `sharesFetch(list, {max})` -> (out, fetched, failed)
    async fn shares_fetch(self: &Arc<Self>, list: Option<&Value>, max: usize) -> (Map<String, Value>, f64, f64) {
        let codes: Vec<String> = uniq(list.and_then(|l| l.as_array()).map(|a| a.iter().map(|x| js_trim(&js_string(x)).to_uppercase()).collect()).unwrap_or_default()).into_iter().filter(|x| sym_ok(x, false)).take(max).collect();
        self.shares_load();
        let n = now();
        let (mut out, mut want) = (Map::new(), vec![]);
        {
            let s = self.shares.lock().unwrap();
            let cache = s.as_ref().unwrap();
            for c in &codes {
                match cache.get(c) {
                    Some(en) if n - to_num(en.get("at")) < if truthy(en.get("shares")) { 7.0 * 86400000.0 } else { 86400000.0 } => {
                        out.insert(c.clone(), if truthy(en.get("shares")) { en["shares"].clone() } else { Value::Null });
                    }
                    _ => want.push(c.clone()),
                }
            }
        }
        let mut failed = 0.0;
        if !want.is_empty() && !mock_mode() {
            for (i, part) in want.chunks(200).enumerate() {
                if i > 0 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                let rows = match api::toss_request("/api/v1/stocks".into(), json!({"background": true, "query": {"symbols": part.join(",")}})).await {
                    Ok(r) => r,
                    Err(_) => {
                        failed += part.len() as f64;
                        continue;
                    }
                };
                let mut got: HashMap<String, f64> = HashMap::new();
                for r in rows.as_array().cloned().unwrap_or_default() {
                    let sym = str_or_empty(r.get("symbol")).to_uppercase();
                    got.insert(sym, to_num(r.get("sharesOutstanding")));
                }
                let mut s = self.shares.lock().unwrap();
                let cache = s.as_mut().unwrap();
                for c in part {
                    let v = got.get(c).copied().unwrap_or(f64::NAN);
                    let sh = if v.is_finite() && v > 0.0 { num(v) } else { Value::Null };
                    cache.insert(c.clone(), json!({"at": num(n), "shares": sh}));
                    out.insert(c.clone(), sh);
                }
            }
            self.shares_persist();
        }
        (out, want.len() as f64 - failed, failed)
    }
    async fn last_stored_daily(&self, symbol: &str) -> Option<(f64, f64, f64)> {
        if self.clearing() {
            return None;
        }
        let c = super::market_data::engine().latest_daily(symbol, 3.0).await.ok()?;
        let mut b: Option<(f64, f64, f64)> = None;
        for x in c {
            let ts = if api::nullish(x.get("timestamp")) { x.get("time") } else { x.get("timestamp") };
            let t = match ts {
                Some(Value::String(s)) => parse_date(s),
                _ => f64::NAN,
            };
            if b.is_none() || t > b.unwrap().0 {
                let close = to_num(if api::nullish(x.get("close")) { x.get("closePrice") } else { x.get("close") });
                let vol = to_num(if api::nullish(x.get("volume")) { x.get("accumulatedVolume") } else { x.get("volume") });
                b = Some((t, close, vol));
            }
        }
        b.filter(|b| b.1 > 0.0)
    }
    fn refresh_symbol_facts(self: &Arc<Self>) {
        let mut r = self.facts_running.lock().unwrap();
        if r.is_some() {
            return;
        }
        let me = self.clone();
        let f: BoxFut<()> = Box::pin(async move {
            if !(mock_mode() || !api::secret_stored() || quitting()) {
                let list: Vec<String> = uniq(Self::job_symbols(&me.selection_job(&me.read_selection()))).into_iter().filter(|s| sym_ok(s, false)).collect();
                {
                    let mut f = me.symbol_facts.lock().unwrap();
                    for (k, v) in [("status", json!("running")), ("total", json!(list.len())), ("checked", json!(0)), ("known", json!(0)), ("failed", json!(0))] {
                        f.insert(k.into(), v);
                    }
                }
                let mut i = 0;
                while i < list.len() {
                    if quitting() {
                        break;
                    }
                    let part: Vec<Value> = list[i..(i + 200).min(list.len())].iter().map(|s| json!(s)).collect();
                    let (out, fetched, failed) = me.shares_fetch(Some(&Value::Array(part)), 200).await;
                    {
                        let mut f = me.symbol_facts.lock().unwrap();
                        let add = |f: &mut Map<String, Value>, k: &str, n: f64| {
                            let v = to_num(f.get(k)) + n;
                            f.insert(k.into(), num(v));
                        };
                        add(&mut f, "checked", 200f64.min((list.len() - i) as f64));
                        add(&mut f, "known", out.values().filter(|v| truthy(Some(v))).count() as f64);
                        add(&mut f, "failed", failed);
                    }
                    if fetched != 0.0 {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                    i += 200;
                }
                let mut f = me.symbol_facts.lock().unwrap();
                let st = if truthy(f.get("failed")) && !truthy(f.get("known")) { "error" } else { "complete" };
                f.insert("status".into(), json!(st));
                f.insert("at".into(), num(now()));
            }
            *me.facts_running.lock().unwrap() = None;
        });
        let s = f.shared();
        *r = Some(s.clone());
        drop(r);
        tokio::spawn(s);
    }
    async fn refresh_kospi_top(self: &Arc<Self>) {
        if mock_mode() || self.clearing() {
            return;
        }
        let list: Vec<String> = super::history_packs::pack("kospi").map(super::history_packs::symbols_of).unwrap_or_default().into_iter().filter(|s| s.len() == 6 && s.ends_with('0') && s.bytes().all(|c| c.is_ascii_digit())).collect();
        let lv = Value::Array(list.iter().map(|s| json!(s)).collect());
        let (shares, _, _) = self.shares_fetch(Some(&lv), 2000).await;
        let mut close = Map::new();
        for s in &list {
            if let Some(b) = self.last_stored_daily(s).await {
                close.insert(s.clone(), num(b.1));
            }
        }
        let top = super::minute_gap::top_by_cap(&list, &shares, &close, 200.0);
        if top.len() < 150 {
            return;
        }
        *self.kospi_top.lock().unwrap() = top.clone();
        let _ = write_text(&self.data_dir().join("kospi-top200.json"), &api::compact(&json!({"version": 1, "at": num(now()), "symbols": top})));
        self.set_download_priority();
        self.queue_kr_minutes();
    }
    fn set_download_priority(&self) {
        let mut p: Vec<Value> = self.user_priority.lock().unwrap().clone();
        p.extend(self.kospi_top.lock().unwrap().iter().map(|s| json!(s)));
        self.download.set_priority(&Value::Array(p));
    }

    // ---- account (OrderService part)
    async fn accounts(&self) -> Result<Value, ApiErr> {
        order_service().accounts().await
    }

    async fn coverage_of(&self, a: &Value) -> Result<Value, ApiErr> {
        let syms = a.get("symbols");
        let raw: Vec<String> = match syms {
            Some(Value::Array(x)) => x.iter().map(js_string).collect(),
            other => {
                let s = str_or_empty(other);
                s.split(['s', ',']).map(String::from).collect()
            }
        };
        let list: Vec<String> = raw.into_iter().map(|s| js_trim(&s).to_uppercase()).filter(|s| sym_ok(s, false)).take(20).collect();
        if list.is_empty() {
            return Err(e(l("ui.27009b802188")));
        }
        let mut out = vec![];
        for s in list {
            out.push(self.store.coverage(&s).await.map_err(es)?);
        }
        Ok(Value::Array(out))
    }
    fn control(&self) -> Value {
        let broker = api::read_json(&self.data_dir().join("broker-settings.json")).unwrap_or(json!({}));
        let active = broker.get("activeProvider").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("toss"));
        let free_kr = broker.get("free").and_then(|f| f.get("kr")).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("penny"));
        json!({"autoEnabled": self.opts.auto_history, "mockMode": mock_mode(), "tossConfigured": api::secret_stored(), "alpacaConfigured": self.alpaca.configured(), "selection": self.read_selection(),
            "providers": {"active": active, "freeUS": self.us_source(), "freeKR": free_kr},
            "paths": {"primary": self.store.dir.to_string_lossy(), "broker": self.data_dir().join("broker-history").to_string_lossy(), "yahoo": super::market_data::engine().stores.yahoo_dir().to_string_lossy()},
            "download": Value::Object(self.download.state()), "alpaca": self.alpaca.state_value(), "yahoo": self.yahoo.snapshot()})
    }
    async fn read_stored(&self, req: &Value) -> Result<Value, ApiErr> {
        if self.clearing() {
            return Ok(json!({"candles": [], "source": "clearing"}));
        }
        let adj = if api::nullish(req.get("adjusted")) { json!(true) } else { req["adjusted"].clone() };
        super::market_data::engine().get_bars(&spread(req, vec![("adjusted", adj)]), None).await.map_err(es)
    }
}

// ---------------------------------------------------------------- timers
fn every(first_ms: u64, period_ms: Option<u64>, f: Arc<dyn Fn() -> BoxFut<()> + Send + Sync>) -> tokio::task::AbortHandle {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(first_ms)).await;
        f().await;
        if let Some(p) = period_ms {
            let mut iv = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_millis(p), Duration::from_millis(p));
            loop {
                iv.tick().await;
                f().await;
            }
        }
    })
    .abort_handle()
}
fn every_split(first_ms: u64, period_ms: u64, f: Arc<dyn Fn() -> BoxFut<()> + Send + Sync>) -> Vec<tokio::task::AbortHandle> {
    // setTimeout(f, first) + setInterval(f, period), both from start
    let f2 = f.clone();
    vec![every(first_ms, None, f), every(period_ms, Some(period_ms), f2)]
}

/// The timers registerToss starts (yahoo sync, minute gaps, auto history, recovery, live-minute snapshot, top-up, kospi
/// top 200, symbol facts, upkeep).
pub fn start_timers(t: &Arc<Toss>) {
    let mut app = vec![];
    let mut win = vec![];
    let auto = t.opts.auto_history;
    if auto {
        app.extend(every_split(60000, 3600000, Arc::new(|| {
            Box::pin(async {
                match toss().download.top_up_daily() {
                    Ok(n) if n > 0.0 => crate::host::log(&format!("daily top-up {n}")),
                    Ok(_) => {}
                    Err(x) => crate::host::log(&format!("daily top-up: {x}")),
                }
            })
        })));
    }
    app.extend(every_split(0, 3600000, Arc::new(|| Box::pin(async { toss().sync_yahoo(None); }))));
    app.extend(every_split(60000, 30 * 60000, Arc::new(|| Box::pin(async { toss().queue_kr_minutes(); }))));
    win.push(every(6000, None, Arc::new(|| Box::pin(async { toss().automatic_history().await }))));
    win.push(every(5 * 60000, Some(5 * 60000), Arc::new(|| {
        Box::pin(async {
            let t = toss();
            if t.paused_this_run.load(Ordering::SeqCst) || quitting() {
                return;
            }
            if t.download.state_status() == "error" && !t.download.running() && now() - t.download.last_error_at() >= 15.0 * 60e3 {
                t.download.set_user_paused(false);
                t.automatic_history().await;
            }
        })
    })));
    win.push(every(15000, Some(15000), Arc::new(|| {
        Box::pin(async {
            let t = toss();
            if t.snapshot_busy.load(Ordering::SeqCst) || mock_mode() || stream::state() != "connected" {
                return;
            }
            // reset on every way out, also when this timer is aborted in the middle (stop_background waits for it)
            struct Busy<'a>(&'a AtomicBool);
            impl Drop for Busy<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            t.snapshot_busy.store(true, Ordering::SeqCst);
            let _busy = Busy(&t.snapshot_busy);
            for symbol in stream::symbols() {
                if stream::main_window().is_none() || quitting() {
                    break;
                }
                let _ = t.market_candles(json!({"symbol": symbol, "interval": "1m", "count": 200, "adjusted": true}), false, true).await;
            }
        })
    })));
    app.extend(every_split(90000, 24 * 3600000, Arc::new(|| Box::pin(async { toss().refresh_kospi_top().await }))));
    app.extend(every_split(20000, 6 * 3600000, Arc::new(|| Box::pin(async { toss().refresh_symbol_facts() }))));
    app.push(every(15000, Some(86400000), Arc::new(|| Box::pin(async { toss().upkeep().await }))));
    t.app_timers.lock().unwrap().extend(app);
    t.window_timers.lock().unwrap().extend(win);
}

// ---------------------------------------------------------------- IPC
type HFn = Arc<dyn Fn(Value, u64) -> BoxFut<Result<Value, ApiErr>> + Send + Sync>;
fn handle(r: &mut Router, ch: &str, f: HFn) {
    r.handle(ch, move |c| {
        let raw = c.args.first().cloned().unwrap_or_else(undef);
        let p = api::unwrap_keep(raw);
        let p = if truthy(Some(&p)) { p } else { json!({}) };
        let fut = f(p, c.win);
        async move { Ok(envelope(fut.await)) }
    });
}
/// What `handle` answers for one result: `{ok:true,data}` / `{ok:false,error:{message,status}}`.
fn envelope(r: Result<Value, ApiErr>) -> Value {
    match r {
        Ok(d) => crate::ipc::ok_envelope(d, |v| crate::ipc::wrap(for_ipc(v))),
        Err(x) => json!({"ok": false, "error": {"message": x.message, "status": num(if x.status == 0.0 || x.status.is_nan() { 0.0 } else { x.status })}}),
    }
}
/// `market:stored-history-batch` (3.4.4, toss-backend.cjs): an array of `market:stored-history` requests in one IPC ->
/// `{ok:true,data:[...]}`, one item per request in order, each exactly what the single channel answers for it (a failed item
/// stays inside its item). A non-array argument gives `[]`; a falsy item reads as `{}` (the single channel's `payload||{}`).
/// Items run in parallel on the runtime (the JS `Promise.all`). Not through `h!`: the items are finished envelopes already.
fn handle_stored_batch(r: &mut Router) {
    r.handle("market:stored-history-batch", |c| {
        let p = api::unwrap_keep(c.args.first().cloned().unwrap_or_else(undef));
        async move {
            let tasks: Vec<_> = p
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|q| {
                    let q = if truthy(Some(&q)) { q } else { json!({}) };
                    tauri::async_runtime::spawn(async move { toss().read_stored(&q).await })
                })
                .collect();
            let mut items = Vec::with_capacity(tasks.len());
            for t in tasks {
                let one = envelope(t.await.unwrap_or_else(|e| Err(ApiErr::new(e.to_string()))));
                // `ok_envelope` may keep a JSON-text answer as text; inside the array it has to be a value
                items.push(match crate::ipc::raw_text(&one) {
                    Some(s) => serde_json::from_str(s).unwrap_or(Value::Null),
                    None => one,
                });
            }
            Ok(json!({"ok": true, "data": items}))
        }
    });
}
macro_rules! h {
    ($r:expr, $ch:expr, |$p:ident, $w:ident| $body:expr) => {
        handle($r, $ch, Arc::new(move |$p: Value, $w: u64| -> BoxFut<Result<Value, ApiErr>> {
            #[allow(unused_variables)]
            let ($p, $w) = ($p, $w);
            Box::pin(async move { $body })
        }))
    };
}

fn options(ctx: &Ctx) -> Opts {
    if ctx.app.is_some() {
        return Opts { auto_history: std::env::var_os("OPENALGO_NO_AUTO_HISTORY").is_none(), import_previous: false, mock_downloads: false, timers: true };
    }
    let o = std::env::var("PENNY_TOSS_OPTIONS").ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).unwrap_or(json!({}));
    Opts {
        auto_history: o.get("autoHistory").and_then(|v| v.as_bool()).unwrap_or(false),
        import_previous: o.get("importPrevious").and_then(|v| v.as_bool()).unwrap_or(false),
        mock_downloads: o.get("mockDownloads").and_then(|v| v.as_bool()).unwrap_or(false),
        timers: o.get("timers").and_then(|v| v.as_bool()).unwrap_or(false),
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    // JS registerToss runs only in the real app. In the headless contract harness it would write files
    // (history-location.json, settings...) into every other batch's temp userData, so there it starts only for the
    // toss contract test, which always passes PENNY_TOSS_OPTIONS.
    if ctx.app.is_none() && std::env::var_os("PENNY_TOSS_OPTIONS").is_none() {
        return;
    }
    let opts = options(ctx);
    let timers = opts.timers;
    let t = build(ctx, opts);
    let _ = TOSS.set(t.clone());
    api::set_throttle_hook(Arc::new(stream::apply_throttling));
    stream::set_last_cleanup(Arc::new(|| {
        let t = toss();
        for h in t.window_timers.lock().unwrap().drain(..) {
            h.abort();
        }
        t.prefetch.stop();
        t.download.pause(t.download.user_paused());
        stream::cleanup(false);
    }));
    if ctx.app.is_none() {
        // headless harness: window 1 is the main window registerToss got
        stream::attach_window(1);
    }
    if timers {
        // timers need the runtime: start them from a task once the router is built
        let t2 = t.clone();
        tauri::async_runtime::spawn(async move { start_timers(&t2) });
    }
    register_channels(r);
    // the native boot has no sidecar: nothing may call these then (the headless harness tests them)
    if ctx.app.is_none() || !crate::boot::native() {
        register_internal(r);
    }
}

/// Host-internal channels for the sidecar stand-in `rust-host/hosted/toss-backend.cjs` (other JS modules still call
/// toss-backend's exports while they live in the sidecar). Result: `{ok, data}` / `{ok:false, error:{message,status,tokenReplaced}}`.
fn register_internal(r: &mut Router) {
    fn env(x: Result<Value, ApiErr>) -> Value {
        match x {
            Ok(d) => json!({"ok": true, "data": crate::ipc::wrap(for_ipc(d))}),
            Err(x) => json!({"ok": false, "error": {"message": x.message, "status": num(x.status), "tokenReplaced": x.token_replaced}}),
        }
    }
    r.handle("__toss:attach", |c| async move {
        stream::attach_window(c.arg(0).as_u64().unwrap_or(c.win));
        Ok(json!({"ok": true}))
    });
    r.handle("__toss:closed", |c| async move {
        stream::window_closed(c.arg(0).as_u64().unwrap_or(c.win));
        Ok(json!({"ok": true}))
    });
    r.handle("__toss:request", |c| async move {
        let path = c.arg(0).as_str().unwrap_or("").to_string();
        let opts = api::unwrap_keep(c.args.get(1).cloned().unwrap_or(json!({})));
        // read-only whatever the order switch says: the sidecar only reads through this channel (keys go through
        // __toss:save-verify, orders through order:place / order:cancel)
        if opts.is_object() && !api::is_get(&opts) {
            return Ok(env(Err(ApiErr::new("ORDERS_OFF"))));
        }
        Ok(env(api::toss_request(path, if opts.is_object() { opts } else { json!({}) }).await))
    });
    r.handle("__toss:save-verify", |c| async move { Ok(env(api::save_and_verify_credentials(&crate::ipc::unwrap(c.arg(0).clone())).await)) });
    r.handle("__toss:raw-settings", |_c| async move { Ok(env(Ok(Value::Object(raw_settings())))) });
    r.handle("__toss:accounts", |_c| async move { Ok(env(accounts().await)) });
    r.handle("__toss:quotes", |c| async move { Ok(env(quotes(&js_string(c.arg(0))).await)) });
    r.handle("__toss:stop-background", |_c| async move {
        stop_background().await;
        Ok(json!({"ok": true}))
    });
    r.handle("__toss:quitting", |c| async move {
        set_quitting(c.arg(0).as_bool().unwrap_or(true));
        Ok(json!({"ok": true}))
    });
    r.handle("__toss:history-tool", |c| async move {
        let name = c.arg(0).as_str().unwrap_or("").to_string();
        Ok(match history_tools(&name, crate::ipc::unwrap(c.arg(1).clone())).await {
            Some(x) => env(x),
            None => json!({"ok": false, "error": {"message": format!("unknown tool {name}")}}),
        })
    });
    r.handle("__toss:us-source", |_c| async move { Ok(json!(us_history_source())) });
    r.handle("__toss:candles", |c| async move {
        let req = crate::ipc::unwrap(c.arg(1).clone());
        Ok(env(match c.arg(0).as_str() {
            Some("alpacaDaily") => alpaca_daily_candles(req).await,
            _ => toss_candles(req).await,
        }))
    });
}

const LINKS: [(&str, &str); 28] = [
    ("creator", "https://x.com/dorytossy"), ("toss", "https://openapi.tossinvest.com/"), ("tossWts", "https://www.tossinvest.com/"), ("alpacaSignup", "https://app.alpaca.markets/signup"),
    ("alpacaKeys", "https://app.alpaca.markets/paper/dashboard/overview"), ("alpacaDocs", "https://docs.alpaca.markets/docs/about-market-data-api"), ("aaii", "https://www.aaii.com/sentimentsurvey/sent_results"),
    ("coinalyzeKey", "https://coinalyze.net/account/api-key/"), ("itickKey", "https://itick.org/register"), ("fredKey", "https://fredaccount.stlouisfed.org/apikeys"), ("tradytics", "https://tradytics.com/"), ("fmpKey", "https://site.financialmodelingprep.com/register"), ("dartKey", "https://opendart.fss.or.kr/uss/umt/EgovMberInsertView.do"),
    ("xaiKey", "https://console.x.ai/"), ("aiChatgpt", "https://chatgpt.com/"), ("aiClaude", "https://claude.ai/new"), ("aiGemini", "https://gemini.google.com/app"), ("aiGrok", "https://grok.com/"),
    ("license", "https://github.com/koala-1234/penny-chart-source/blob/main/LICENSING.md"), ("source", "https://github.com/koala-1234/penny-chart-source"),
    ("aiPerplexity", "https://www.perplexity.ai/"), ("aiCopilot", "https://copilot.microsoft.com/"),
    ("breadthZbt", "https://articles.stockcharts.com/article/articles-arthurhill-2025-03-two-ways-to-use-the-zweig-brea-495/"),
    ("breadthMco", "https://chartschool.stockcharts.com/table-of-contents/market-indicators/mcclellan-oscillator"), ("breadthHo", "https://en.wikipedia.org/wiki/Hindenburg_Omen"),
    ("breadthTitanic", "https://articles.stockcharts.com/article/stockcharts-insider-the-titanic-syndrome-a-crash-warning-explained-from-the-iceberg-up/"),
    ("breadthDiv", "https://chartschool.stockcharts.com/table-of-contents/market-indicators/advance-decline-line"), ("breadthNhnl", "https://chartschool.stockcharts.com/table-of-contents/market-indicators/net-new-52-week-highs"),
];
const COLORS: [&str; 11] = super::watch_defaults::COLORS;

fn regular_minutes(time_s: f64, kr: bool) -> Option<i64> {
    let ts = jiff::Timestamp::from_millisecond((time_s * 1000.0) as i64).ok()?;
    let tz = jiff::tz::TimeZone::get(if kr { "Asia/Seoul" } else { "America/New_York" }).ok()?;
    let z = ts.to_zoned(tz);
    Some(z.hour() as i64 * 60 + z.minute() as i64)
}

fn register_channels(r: &mut Router) {
    h!(r, "settings:get", |p, w| {
        let mut s = api::public_settings();
        s.shift_remove("clientId");
        s.insert("hasClientId".into(), json!(truthy(raw_settings().get("clientId"))));
        Ok(Value::Object(s))
    });
    h!(r, "settings:save", |p, w| {
        let has = |k: &str| p.get(k).is_some();
        let s = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("\u{0}").to_string();
        if has("wickDisplay") && !["original", "soft", "hidden"].contains(&s("wickDisplay").as_str()) {
            return Err(e(l("ui.f14bcd65b75e")));
        }
        if has("priceView") && !["body", "native"].contains(&s("priceView").as_str()) {
            return Err(e(l("ui.6d28044103a0")));
        }
        if has("sessionMode") && !["all", "regular"].contains(&s("sessionMode").as_str()) {
            return Err(e(l("ui.eb672d2742e6")));
        }
        let mut allowed = Map::new();
        for k in ["clientId", "clientSecret", "mockMode", "defaultSymbol", "defaultInterval", "liveOrdersEnabled", "accountSeq", "smoothRendering", "wickDisplay", "priceView", "sessionMode"] {
            if let Some(v) = p.get(k) {
                allowed.insert(k.into(), v.clone());
            }
        }
        let mut s = api::write_settings(&allowed)?;
        if ["clientId", "clientSecret", "mockMode"].iter().any(|k| allowed.contains_key(*k)) {
            let t = toss();
            t.prefetch.stop();
            t.download.pause(t.download.user_paused());
            stream::cleanup(false);
            t.candle_cache.lock().unwrap().clear();
            t.sync_yahoo(None);
            let t2 = t.clone();
            tokio::spawn(async move { t2.automatic_history().await });
        }
        s.shift_remove("clientId");
        s.insert("hasClientId".into(), json!(truthy(raw_settings().get("clientId"))));
        Ok(Value::Object(s))
    });
    h!(r, "market:session-calendar", |p, w| {
        let market = p.get("market").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let date = str_or_empty(p.get("date"));
        let date_ok = date.len() == 10 && date.bytes().enumerate().all(|(i, c)| if i == 4 || i == 7 { c == b'-' } else { c.is_ascii_digit() });
        if !["KR", "US"].contains(&market.as_str()) || !date_ok {
            return Err(e(l("ui.aa3020fbe4f8")));
        }
        let t = toss();
        let key = format!("{market}|{date}");
        if let Some(en) = t.calendar.lock().unwrap().get(&key) {
            if now() - to_num(en.get("at")) < 86400000.0 {
                return Ok(en.get("data").cloned().unwrap_or(undef()));
            }
        }
        let pending = t.calendar_pending.lock().unwrap().get(&key).cloned();
        if let Some(f) = pending {
            return f.await;
        }
        let (k2, t2) = (key.clone(), t.clone());
        let task: BoxFut<Result<Value, ApiErr>> = Box::pin(async move {
            let r = api::toss_request(format!("/api/v1/market-calendar/{market}"), json!({"background": true, "query": {"date": date}})).await;
            if let Ok(data) = &r {
                let text = {
                    let mut c = t2.calendar.lock().unwrap();
                    c.insert(k2.clone(), json!({"at": num(now()), "data": data}));
                    api::compact(&Value::Object(c.clone()))
                };
                if let Err(x) = write_text(&t2.data_dir().join("session-calendar.json"), &text) {
                    t2.calendar_pending.lock().unwrap().remove(&k2);
                    return Err(x);
                }
            }
            t2.calendar_pending.lock().unwrap().remove(&k2);
            r
        });
        let s = shared(task);
        t.calendar_pending.lock().unwrap().insert(key, s.clone());
        s.await
    });
    h!(r, "settings:test", |p, w| {
        let cred = if truthy(p.get("clientId")) { Some(&p) } else { None };
        api::get_token(cred).await?;
        Ok(json!({"tokenOk": true}))
    });
    h!(r, "market:candles", |p, w| {
        if !sym_ok(&str_or_empty(p.get("symbol")), true) {
            return Err(e(l("ui.5b82b8d45349")));
        }
        let t = toss();
        let adj = if api::nullish(p.get("adjusted")) { json!(true) } else { p["adjusted"].clone() };
        let key = key_of(vec![p.get("symbol").cloned(), p.get("interval").cloned(), p.get("count").cloned(), p.get("before").cloned(), Some(adj), Some(json!(t.us_source()))]);
        let max_age = if truthy(p.get("before")) { 300000.0 } else { 5000.0 };
        if let Some(f) = cache_get(&t.candle_cache, &key, max_age) {
            return f.await;
        }
        let f = shared(t.market_candles(p.clone(), false, true));
        cache_set(&t.candle_cache, key.clone(), f.clone(), 128);
        let r = f.await;
        if r.is_err() {
            cache_del(&t.candle_cache, &key);
        }
        r
    });
    h!(r, "market:history", |p, w| {
        let t = toss();
        if mock_mode() || t.clearing() {
            return Ok(json!({"candles": [], "source": "mock"}));
        }
        t.read_stored(&p).await
    });
    h!(r, "market:stored-history", |p, w| toss().read_stored(&p).await);
    handle_stored_batch(r);
    h!(r, "market:shares", |p, w| Ok(Value::Object(toss().shares_fetch(p.get("symbols"), 400).await.0)));
    h!(r, "market:facts", |p, w| {
        let t = toss();
        let codes: Vec<String> = uniq(p.get("symbols").and_then(|v| v.as_array()).map(|a| a.iter().map(|x| js_trim(&js_string(x)).to_uppercase()).collect()).unwrap_or_default()).into_iter().filter(|x| sym_ok(x, false)).take(200).collect();
        let cv = Value::Array(codes.iter().map(|s| json!(s)).collect());
        let shares = t.shares_fetch(Some(&cv), 400).await.0;
        let mut out = Map::new();
        for c in &codes {
            let b = t.last_stored_daily(c).await;
            let sh = shares.get(c).filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null);
            let (close, vol, date) = match b {
                Some((tm, cl, vo)) => (
                    if cl != 0.0 && !cl.is_nan() { num(cl) } else { Value::Null },
                    if vo != 0.0 && !vo.is_nan() { num(vo) } else { Value::Null },
                    json!(super::hub_common::iso_opt(tm).ok_or_else(|| e("Invalid time value"))?.chars().take(10).collect::<String>()),
                ),
                None => (Value::Null, Value::Null, Value::Null),
            };
            out.insert(c.clone(), json!({"shares": sh, "close": close, "volume": vol, "date": date}));
        }
        Ok(Value::Object(out))
    });
    h!(r, "market:facts-refresh", |p, w| {
        let t = toss();
        t.refresh_symbol_facts();
        let f = t.symbol_facts.lock().unwrap().clone();
        Ok(Value::Object(f))
    });
    h!(r, "market:history-remote", |p, w| {
        let symbol = str_or_empty(p.get("symbol")).to_uppercase();
        if !sym_ok(&symbol, false) {
            return Err(e(l("ui.cd949058546a")));
        }
        let t = toss();
        let key = key_of(vec![Some(json!(symbol)), p.get("interval").cloned(), p.get("before").cloned(), p.get("limit").cloned(), p.get("sessionMode").cloned()]);
        if let Some(f) = cache_get(&t.remote_cache, &key, 30000.0) {
            return f.await;
        }
        let (t2, p2, sym2) = (t.clone(), p.clone(), symbol.clone());
        let f = shared(Box::pin(async move { history_remote(&t2, &p2, &sym2).await }));
        cache_set(&t.remote_cache, key.clone(), f.clone(), 64);
        let r = f.await;
        if r.is_err() {
            cache_del(&t.remote_cache, &key);
        }
        r
    });
    h!(r, "market:coverage", |p, w| {
        let c = super::market_data::engine().coverage();
        let sym = g(&p, "symbol").cloned();
        let series = c.snapshot(sym.as_ref().and_then(|s| s.as_str()));
        let up = sym.as_ref().filter(|s| truthy(Some(s))).map(|s| js_string(s).to_uppercase());
        let log: Vec<Value> = c.log().into_iter().filter(|r| up.as_ref().is_none_or(|u| r.get("symbol").and_then(|v| v.as_str()) == Some(u.as_str()))).collect();
        let n = log.len();
        Ok(json!({"series": series, "requests": log.into_iter().skip(n.saturating_sub(100)).collect::<Vec<_>>()}))
    });
    h!(r, "market:ensure", |p, w| {
        let range = p.get("range").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!({}));
        super::market_data::engine().ensure(json!({"symbol": p.get("symbol").cloned().unwrap_or(undef()), "interval": "1d", "range": range}), None).await
    });
    h!(r, "market:history-stats", |p, w| {
        let t = toss();
        let main = t.store.stats().await.map_err(es)?;
        let eng = super::market_data::engine();
        let mut seen = vec![super::market_data::resolve(&t.store.dir)];
        let scopes = eng.stores.broker_scopes().await;
        let mut others = vec![eng.stores.yahoo(), eng.stores.alpaca()];
        others.extend(scopes.iter().map(|s| eng.stores.broker(s)));
        let (mut candles, mut bytes, mut series) = (to_num(main.get("candles")), to_num(main.get("bytes")), to_num(main.get("series")));
        let z = |f: f64| if f.is_nan() { 0.0 } else { f };
        candles = z(candles);
        bytes = z(bytes);
        series = z(series);
        for x in others {
            let d = super::market_data::resolve(&x.dir);
            if seen.contains(&d) {
                continue;
            }
            seen.push(d);
            if let Ok(s) = x.stats().await {
                candles += z(to_num(s.get("candles")));
                bytes += z(to_num(s.get("bytes")));
                series += z(to_num(s.get("series")));
            }
        }
        let gm = |k: &str| main.get(k).cloned().unwrap_or(undef());
        Ok(spread(&main, vec![("candles", num(candles)), ("bytes", num(bytes)), ("series", num(series)), ("primary", json!({"candles": gm("candles"), "bytes": gm("bytes"), "series": gm("series")})), ("coverageWarmup", t.warmup.snapshot())]))
    });
    h!(r, "market:rollup", |p, w| {
        let t = toss();
        t.warmup.ensure(&str_or_empty(p.get("symbol")));
        super::market_data::engine().get_rollup_text(&p).await.map(|t| crate::ipc::raw_json(&t)).map_err(es)
    });
    h!(r, "net:public-ip", |p, w| {
        let t = toss();
        if !truthy(p.get("force")) {
            if let Some(ip) = t.public_ip.lock().unwrap().clone() {
                if now() - to_num(ip.get("at")) < 600000.0 {
                    return Ok(ip);
                }
            }
        }
        let fail = || e(t_("en103.main.toss.ip"));
        let res = penny_core::http::send(penny_core::http::Request::get("https://api.ipify.org?format=json").timeout(6000)).await.map_err(|_| e("fetch failed"))?;
        if !res.ok() {
            return Err(fail());
        }
        let j: Value = serde_json::from_slice(&res.body).map_err(|x| es(format!("Unexpected token in JSON: {x}")))?;
        let ip = j.get("ip").filter(|v| truthy(Some(v))).map(js_string).unwrap_or_default();
        let ok = (3..=45).contains(&ip.len()) && ip.chars().all(|c| c.is_ascii_hexdigit() || c == '.' || c == ':');
        if !ok {
            return Err(fail());
        }
        let v = json!({"ip": ip, "at": num(now())});
        *t.public_ip.lock().unwrap() = Some(v.clone());
        Ok(v)
    });
    h!(r, "app:open-link", |p, w| {
        let id = p.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let Some((_, url)) = LINKS.iter().find(|(k, _)| *k == id) else { return Err(e(l("ui.8956333f8591"))) };
        let t = toss();
        super::market_common::open_external(&t.ctx, url).map_err(es)?;
        Ok(json!({"opened": id}))
    });
    h!(r, "history:location", |p, w| {
        let t = toss();
        let bytes = t.store.stats().await.map_err(es)?.get("bytes").cloned().unwrap_or(undef());
        Ok(json!({"path": t.store.dir.to_string_lossy(), "root": t.history_root, "default": t.ctx.user_data.to_string_lossy(), "bytes": bytes}))
    });
    h!(r, "history:retention", |p, w| {
        let t = toss();
        let levels = json!({"1": {"quarterMonths": 24, "krMinuteDays": 61}, "2": {"quarterMonths": 60, "krMinuteDays": 183}, "3": {"quarterMonths": 120, "krMinuteDays": 366}});
        Ok(json!({"level": retention_level(&t.store.retention()), "levels": levels, "estimate": t.store.retention_estimate().await}))
    });
    h!(r, "history:retention-set", |p, w| {
        let t = toss();
        let from = retention_level(&t.store.retention());
        let to = super::history_location::write_retention(&t.ctx.user_data.to_string_lossy(), to_num(p.get("level"))).map_err(es)? as i64;
        t.store.set_retention(json!(to));
        *t.alpaca.depth_months.lock().unwrap() = Some(to_num(retention_of(&json!(to)).get("quarterMonths")));
        if to != from {
            if !t.alpaca.user_paused() && (t.alpaca.running() || t.alpaca.status() == "complete") && !t.alpaca.task_symbols().is_empty() {
                let t2 = t.clone();
                tokio::spawn(async move {
                    let syms = t2.alpaca.task_symbols();
                    t2.alpaca.update(&syms);
                });
            }
            if to < from {
                let t2 = t.clone();
                tokio::spawn(async move { t2.upkeep().await });
            }
        }
        Ok(json!({"level": to, "from": from}))
    });
    h!(r, "history:location-set", |p, w| {
        let t = toss();
        let Some(_app) = t.ctx.app.clone() else { return Err(e("dialog.showOpenDialog is not a function")) };
        let d = super::prefs_common::Dialog { kind: super::prefs_common::Kind::OpenFolder, title: l("ui.2b5ca7c66209"), default_path: Some(t.history_root.clone()), filter: None };
        let Some(to) = super::prefs_common::show(&t.ctx, stream::main_window().unwrap_or(w), d).await else { return Ok(json!({"changed": false})) };
        if super::market_data::resolve(std::path::Path::new(&to)) == super::market_data::resolve(std::path::Path::new(&t.history_root)) {
            return Ok(json!({"changed": false}));
        }
        let bytes = to_num(t.store.stats().await.map_err(es)?.get("bytes"));
        let gb = format!("{:.1}", bytes / 1073741824.0);
        let buttons = vec![l("ui.19b2d19bc141"), format!("{}{gb} GB)", l("ui.217fcfbd8578")), l("ui.03727205db33")];
        let a = show_message_box(&t.ctx, stream::main_window(), "question", buttons, 0, None, l("ui.4afd87750aa2"), Some(format!("{}{to}{}", l("ui.ca86be2a98a2"), l("ui.173884252a6d")))).await?;
        if a == 0 {
            return Ok(json!({"changed": false}));
        }
        super::history_location::schedule(&t.ctx.user_data.to_string_lossy(), &json!({"from": t.history_root, "to": to, "move": a == 1})).map_err(es)?;
        let ctx = t.ctx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            relaunch(&ctx);
        });
        Ok(json!({"changed": true, "path": to}))
    });
    h!(r, "market:history-folder", |p, w| {
        let t = toss();
        std::fs::create_dir_all(&t.store.dir).map_err(|x| es(x.to_string()))?;
        if truthy(p.get("open")) {
            let err = open_path(&t.ctx, &t.store.dir);
            if !err.is_empty() {
                return Err(es(err));
            }
        }
        Ok(json!({"path": t.store.dir.to_string_lossy()}))
    });
    h!(r, "flow:toss", |p, w| {
        let symbol = js_trim(&str_or_empty(p.get("symbol"))).to_uppercase();
        if !(symbol.len() == 6 && symbol.bytes().all(|c| c.is_ascii_digit())) {
            return Err(e(l("ui.9ba23dbc2fd2")));
        }
        if mock_mode() {
            return Err(e(l("ui.a7fe09cdef34")));
        }
        let (a, b) = futures_util::future::join(
            api::toss_request(format!("/api/v1/stocks/{symbol}/investor-trading"), json!({"query": {"count": 5}})),
            api::toss_request(format!("/api/v1/stocks/{symbol}/program-trades"), json!({"query": {"count": 5}})),
        )
        .await;
        let (investor, program) = (a?, b?);
        penny_core::toss_flow::normalize(&investor, &program, &json!(symbol), now(), &t_("en103.main.tossFlow.note")).map_err(|x| es(x.to_string()))
    });
    h!(r, "market:prefetch-start", |p, w| {
        let t = toss();
        if t.download.running() {
            return Err(e(l("ui.dba9d5c2a50e")));
        }
        t.prefetch.start(&p).map_err(es)
    });
    h!(r, "market:prefetch-stop", |p, w| Ok(toss().prefetch.stop()));
    h!(r, "market:prefetch-state", |p, w| Ok(toss().prefetch.snapshot()));
    h!(r, "market:history-packs", |p, w| Ok(Value::Array(super::history_packs::packs().to_vec())));
    h!(r, "data:diagnostics", |p, w| {
        let t = toss();
        Ok(t.diagnostics.overview(&t.control()))
    });
    // STAGE10-TODO(data-diagnostics inspect): no S&P 500 scan in Rust yet; the overview is returned as JS does while a scan runs
    h!(r, "data:inspect-sp500", |p, w| {
        let t = toss();
        Ok(t.diagnostics.overview(&t.control()))
    });
    h!(r, "data:activity", |p, w| toss().diagnostics.report_activity(Some(&p)).map_err(es));
    h!(r, "data:yahoo-configure", |p, w| {
        let Some(enabled) = p.get("enabled").and_then(|v| v.as_bool()) else { return Err(e(t_("en103.main.toss.enabled"))) };
        let t = toss();
        t.sync_yahoo(None);
        t.kr_yahoo.configure(enabled).await;
        Ok(t.yahoo.configure(enabled).await)
    });
    h!(r, "market:download-priority", |p, w| {
        let t = toss();
        let syms = p.get("symbols").cloned();
        *t.user_priority.lock().unwrap() = syms.as_ref().and_then(|v| v.as_array().cloned()).unwrap_or_default();
        t.set_download_priority();
        t.alpaca.set_priority(&syms.unwrap_or(undef()));
        t.queue_kr_minutes();
        Ok(json!({"count": t.download.priority_size()}))
    });
    h!(r, "market:fill-minute-gap", |p, w| {
        let sym = str_or_empty(p.get("symbol"));
        if !sym_ok(&sym, true) {
            return Ok(json!({"queued": 0}));
        }
        let t = toss();
        let q = t.minute_gaps.add(&[p["symbol"].clone()], true, 10.0 * 60000.0);
        Ok(spread(&t.minute_gaps.snapshot(), vec![]).as_object().map(|o| {
            let mut m = Map::new();
            m.insert("queued".into(), num(q));
            for (k, v) in o {
                m.insert(k.clone(), v.clone());
            }
            Value::Object(m)
        }).unwrap())
    });
    h!(r, "market:download-selection", |p, w| {
        let t = toss();
        let packs: Vec<Value> = super::history_packs::packs().iter().map(|pk| spread(&super::history_packs::without_symbols(pk), vec![("count", json!(super::history_packs::symbols_of(pk).len()))])).collect();
        Ok(json!({"packs": packs, "selection": t.read_selection(), "macro": {"series": Value::Object(super::desk_services::macro_titles().clone()), "status": t.macro_status.lock().unwrap().clone()}}))
    });
    h!(r, "market:download-apply", |p, w| {
        let t = toss();
        let sel = t.normalize_selection(Some(&p))?;
        write_text(&t.selection_file(), &api::compact(&sel))?;
        t.prefetch.stop();
        while t.prefetch.running() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        if truthy(sel.get("macro")) {
            t.refresh_macro_history();
        }
        if sel["packs"].as_array().is_some_and(|a| a.is_empty()) {
            t.sync_yahoo(Some(sel.clone()));
            t.alpaca.pause(false);
            return Ok(t.download.pause(true));
        }
        t.apply_jobs(&sel)
    });
    h!(r, "history:range-start", |p, w| toss().range.start(&p));
    h!(r, "history:range-status", |p, w| Ok(toss().range.snapshot()));
    h!(r, "history:range-cancel", |p, w| Ok(toss().range.cancel()));
    h!(r, "history:coverage", |p, w| toss().coverage_of(&p).await);
    h!(r, "alpaca:status", |p, w| Ok(toss().alpaca.snapshot()));
    h!(r, "alpaca:save", |p, w| {
        let t = toss();
        let r = t.alpaca.save(&p).await?;
        if let Err(x) = t.apply_jobs(&t.read_selection()) {
            crate::host::log(&x.message);
        }
        let mut m = r.as_object().cloned().unwrap_or_default();
        for (k, v) in t.alpaca.snapshot().as_object().cloned().unwrap_or_default() {
            m.insert(k, v);
        }
        Ok(Value::Object(m))
    });
    h!(r, "alpaca:remove", |p, w| {
        let t = toss();
        t.alpaca.remove().await;
        if let Err(x) = t.apply_jobs(&t.read_selection()) {
            crate::host::log(&x.message);
        }
        Ok(t.alpaca.snapshot())
    });
    h!(r, "market:download-state", |p, w| {
        let t = toss();
        let mut m = Map::new();
        m.insert("tossConfigured".into(), json!(api::secret_stored()));
        if let Value::Object(o) = t.download.snapshot() {
            for (k, v) in o {
                m.insert(k, v);
            }
        }
        let progress = t.minute_gaps.progress.lock().unwrap().clone();
        m.insert("krMinute".into(), spread(&t.minute_gaps.coverage(&t.kr_minute_symbols()), vec![("progress", if truthy(Some(&progress)) { progress } else { Value::Null }), ("auto", json!(t.opts.auto_history))]));
        m.insert("alpaca".into(), t.alpaca.snapshot());
        m.insert("coverageWarmup".into(), t.warmup.snapshot());
        m.insert("yahoo".into(), t.yahoo.snapshot());
        m.insert("krYahoo".into(), spread(&t.kr_yahoo.snapshot(), vec![("active", json!(!t.kr_key_configured()))]));
        let src = t.us_source();
        m.insert("alpacaDaily".into(), if src == "alpaca" { spread(&t.alpaca_daily.snapshot(), vec![("userPaused", json!(t.alpaca.user_paused()))]) } else { Value::Null });
        m.insert("usDailySource".into(), json!(src));
        m.insert("symbolFacts".into(), Value::Object(t.symbol_facts.lock().unwrap().clone()));
        m.insert("tossIpBlocked".into(), json!(api::ip_blocked_at() != 0.0));
        Ok(Value::Object(m))
    });
    h!(r, "market:download-start", |p, w| {
        let t = toss();
        t.prefetch.stop();
        while t.prefetch.running() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        if truthy(p.get("resume")) {
            t.paused_this_run.store(false, Ordering::SeqCst);
            let sel = t.read_selection();
            t.yahoo.configure(true).await;
            t.kr_yahoo.configure(true).await;
            t.alpaca.set_user_paused(false);
            return t.apply_jobs(&sel);
        }
        let want: Vec<String> = p.get("packs").filter(|v| truthy(Some(v))).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let packs: Vec<&Value> = super::history_packs::packs().iter().filter(|pk| want.iter().any(|w| Some(w.as_str()) == pk["id"].as_str())).collect();
        let symbols = if packs.is_empty() { p.get("symbols").cloned().unwrap_or(undef()) } else { json!(packs.iter().flat_map(|pk| super::history_packs::symbols_of(pk)).collect::<Vec<_>>()) };
        let label = if packs.is_empty() { l("ui.13db2e51f24b") } else { packs.iter().map(|pk| js_string(&pk["name"])).collect::<Vec<_>>().join(" + ") };
        let sources: Vec<Value> = packs.iter().map(|pk| super::history_packs::without_symbols(pk)).collect();
        t.download.start(&spread(&p, vec![("symbols", symbols), ("label", json!(label)), ("sources", json!(sources))])).map_err(es)
    });
    h!(r, "market:download-source", |p, w| {
        let t = toss();
        let act = if p.get("action").and_then(|v| v.as_str()) == Some("pause") { "pause" } else { "resume" };
        t.paused_this_run.store(act == "pause", Ordering::SeqCst);
        match p.get("source").and_then(|v| v.as_str()) {
            Some("toss") => {
                if act == "pause" {
                    return Ok(t.download.pause(true));
                }
                t.prefetch.stop();
                while t.prefetch.running() {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
                t.download.set_user_paused(false);
                match t.apply_jobs(&t.read_selection()) {
                    Ok(v) => Ok(v),
                    Err(_) => t.download.resume().map_err(es),
                }
            }
            Some("alpaca") => {
                if act == "pause" {
                    t.alpaca_daily.start(&[]);
                    return Ok(t.alpaca.pause(true));
                }
                t.alpaca.set_user_paused(false);
                t.sync_yahoo(None);
                Ok(t.alpaca.resume())
            }
            _ => Err(e("unknown download source")),
        }
    });
    h!(r, "market:download-pause", |p, w| {
        let t = toss();
        t.paused_this_run.store(true, Ordering::SeqCst);
        t.alpaca_daily.stop();
        t.alpaca.pause(true);
        let result = t.download.pause(true);
        t.yahoo.configure(false).await;
        t.kr_yahoo.configure(false).await;
        Ok(result)
    });
    h!(r, "market:history-clear", |p, w| {
        let t = toss();
        let answer = show_message_box(&t.ctx, stream::main_window(), "warning", vec![l("ui.19b2d19bc141"), l("ui.76738a0ba6bf")], 0, None, l("ui.24579303d384"), Some(l("ui.79657376eb54"))).await?;
        if answer != 1 {
            return Ok(json!({"cancelled": true}));
        }
        t.clearing.store(true, Ordering::SeqCst);
        let r: Result<Value, ApiErr> = async {
            t.minute_gaps.clear();
            t.alpaca_daily.stop();
            t.yahoo.stop();
            t.kr_yahoo.stop();
            t.alpaca.pause(false);
            t.download.pause(true);
            t.prefetch.stop();
            t.download.wait_stopped().await;
            t.alpaca.wait_stopped().await;
            t.yahoo.wait_stopped().await;
            t.kr_yahoo.wait_stopped().await;
            t.alpaca_daily.wait_stopped().await;
            while t.prefetch.running() {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            let eng = super::market_data::engine();
            t.store.clear().await.map_err(es)?;
            eng.stores.yahoo().clear().await.map_err(es)?;
            eng.stores.broker("yahoo-kr-daily").clear().await.map_err(es)?;
            eng.stores.alpaca().clear().await.map_err(es)?;
            t.download.reset().map_err(es)?;
            t.candle_cache.lock().unwrap().clear();
            Ok(json!({"cleared": true}))
        }
        .await;
        t.clearing.store(false, Ordering::SeqCst);
        r
    });
    h!(r, "market:quotes", |p, w| {
        let Some(symbols) = p.get("symbols").and_then(|v| v.as_array()).filter(|a| a.len() <= 50) else { return Err(e(l("ui.e027b72d960d"))) };
        let codes: Vec<String> = uniq(symbols.iter().map(|s| js_trim(&js_string(s)).to_uppercase()).collect()).into_iter().filter(|s| s != "KOSPI" && s != "KOSDAQ").collect();
        if codes.iter().any(|s| !sym_ok(s, false)) {
            return Err(e(l("ui.5b82b8d45349")));
        }
        if codes.is_empty() {
            return Ok(json!([]));
        }
        if mock_mode() {
            return Ok(Value::Array(codes.iter().map(|s| api::mock_snapshot(s)["prices"][0].clone()).collect()));
        }
        let t = toss();
        let key = format!("{}|{}", raw_settings().get("clientId").map(js_string).unwrap_or_else(|| "undefined".into()), codes.join(","));
        if let Some(f) = cache_get(&t.quote_cache, &key, 15000.0) {
            return f.await;
        }
        let (t2, k2) = (t.clone(), key.clone());
        let f = shared(Box::pin(async move {
            let r = api::toss_request("/api/v1/prices".into(), json!({"background": true, "query": {"symbols": codes.join(",")}})).await;
            if r.is_err() {
                cache_del(&t2.quote_cache, &k2);
            }
            r
        }));
        cache_set(&t.quote_cache, key, f.clone(), 100);
        f.await
    });
    h!(r, "window:fullscreen", |p, w| Ok(json!({"fullscreen": toggle_fullscreen(&toss().ctx, w)?})));
    h!(r, "stream:subscribe", |p, w| {
        let charts = match p.get("chartSymbols") {
            None => json!([]),
            Some(v) if crate::ipc::is_undef(v) => json!([]),
            Some(v) => v.clone(),
        };
        let Some(charts) = charts.as_array().filter(|a| a.len() <= 16).cloned() else { return Err(e(l("ui.bd83c1edc64f"))) };
        let Some(symbols) = p.get("symbols").and_then(|v| v.as_array()).filter(|a| a.len() <= 500) else { return Err(e(l("ui.6398459236a3"))) };
        let codes: Vec<String> = uniq(symbols.iter().map(|s| js_trim(&js_string(s)).to_uppercase()).filter(|s| sym_ok(s, false) && s != "KOSPI" && s != "KOSDAQ").collect()).into_iter().take(10).collect();
        let chart_list: Vec<String> = charts.iter().filter_map(|s| s.as_str()).filter(|s| codes.iter().any(|c| c == s)).map(String::from).collect();
        stream::set_window_subscription(w, codes, chart_list);
        Ok(json!({"state": stream::state(), "symbols": stream::symbols()}))
    });
    h!(r, "stream:state", |p, w| Ok(stream::state_value()));
    // 4.0.11: the user works in the app again after another device took the Toss token: take it back and reconnect
    h!(r, "stream:reclaim", |p, w| {
        let was = api::reclaim();
        if was {
            stream::connect();
        }
        Ok(json!({"reclaimed": was, "state": stream::state()}))
    });
    if super::dev_control::test_mode() {
        h!(r, "__test:toss-issue-elsewhere", |p, w| api::issue_token_elsewhere().await.map(|_| json!({"ok": true, "yieldedAt": api::yielded_at()})));
    }
    h!(r, "account:accounts", |p, w| toss().accounts().await);
    h!(r, "account:overview", |p, w| {
        let t = toss();
        let acct = p.get("accountSeq").cloned().unwrap_or(undef());
        let acct_s = if crate::ipc::is_undef(&acct) { "undefined".to_string() } else { js_string(&acct) };
        let accounts = t.accounts().await?;
        if !accounts.as_array().is_some_and(|a| a.iter().any(|x| x.get("accountSeq").map(js_string).unwrap_or_else(|| "undefined".into()) == acct_s)) {
            return Err(e(l("ui.35b81624506a")));
        }
        if let Some(section) = p.get("section").filter(|v| truthy(Some(v))) {
            let route = match section.as_str() {
                Some("openOrders") => Some(("/api/v1/orders", "OPEN")),
                Some("closedOrders") => Some(("/api/v1/orders", "CLOSED")),
                Some("openConditions") => Some(("/api/v1/conditional-orders", "OPEN")),
                Some("closedConditions") => Some(("/api/v1/conditional-orders", "CLOSED")),
                _ => None,
            };
            let cursor = p.get("cursor").and_then(|v| v.as_str()).filter(|c| cursor_ok(c));
            let (Some((url, status)), Some(cursor)) = (route, cursor) else { return Err(e(l("ui.995192721dad"))) };
            let data = api::toss_request(url.into(), json!({"account": true, "accountSeq": acct, "query": {"status": status, "limit": 100, "cursor": cursor}})).await?;
            return Ok(json!({"section": section, "data": data}));
        }
        let pending = t.overview_jobs.lock().unwrap().get(&acct_s).cloned();
        if let Some(f) = pending {
            return f.await;
        }
        let a2 = acct.clone();
        let task: BoxFut<Result<Value, ApiErr>> = Box::pin(async move {
            let mut sections = Map::new();
            let eps: [(&str, &str, Value); 8] = [
                ("holdings", "/api/v1/holdings", json!({})),
                ("krw", "/api/v1/buying-power", json!({"currency": "KRW"})),
                ("usd", "/api/v1/buying-power", json!({"currency": "USD"})),
                ("commissions", "/api/v1/commissions", json!({})),
                ("openOrders", "/api/v1/orders", json!({"status": "OPEN", "limit": 100})),
                ("closedOrders", "/api/v1/orders", json!({"status": "CLOSED", "limit": 100})),
                ("openConditions", "/api/v1/conditional-orders", json!({"status": "OPEN", "limit": 100})),
                ("closedConditions", "/api/v1/conditional-orders", json!({"status": "CLOSED", "limit": 100})),
            ];
            for (key, url, query) in eps {
                let v = if mock_mode() {
                    let m = api::mock_portfolio();
                    let d = match key {
                        "holdings" => m["holdings"].clone(),
                        "krw" => m["buyingPower"]["krw"].clone(),
                        "usd" => m["buyingPower"]["usd"].clone(),
                        _ => json!([]),
                    };
                    json!({"data": d})
                } else {
                    match api::toss_request(url.into(), json!({"account": true, "accountSeq": a2, "query": query})).await {
                        Ok(d) => json!({"data": d}),
                        Err(x) => json!({"error": x.message}),
                    }
                };
                sections.insert(key.into(), v);
            }
            Ok(json!({"accountSeq": a2, "at": num(now()), "sections": sections}))
        });
        let s = shared(task);
        t.overview_jobs.lock().unwrap().insert(acct_s.clone(), s.clone());
        let r = s.await;
        t.overview_jobs.lock().unwrap().remove(&acct_s);
        r
    });
    h!(r, "account:orders", |p, w| orders(p.get("accountSeq"), p.get("status")).await);
    h!(r, "order:place", |p, w| order_service().place(&p, None).await);
    h!(r, "order:cancel", |p, w| order_service().cancel(&p, None).await);
    h!(r, "macro:series", |p, w| {
        let id = p.get("id").map(js_string).unwrap_or_else(|| "undefined".into());
        super::desk_services::macro_series(&id, &api::data_dir(), 750.0, false).await.map_err(|x| ApiErr { message: x.message, status: x.status.unwrap_or(0) as f64, ..Default::default() })
    });
    h!(r, "watch:get", |p, w| {
        let t = toss();
        let legacy = if t.ctx.app.is_some() && std::env::var_os("OPENALGO_OFFLINE_TEST").is_none() { Some(api::app_data_dir().join("openalgo-desktop").join("watchlist.json")) } else { None };
        read_watch(&t, legacy.as_deref())
    });
    h!(r, "watch:save", |p, w| watch_save(&toss(), &p));
}

fn t_(key: &str) -> String {
    t(key, &[])
}

/// `ordersOff()`'s error box (not awaited); OrderService throws Error("error") after it.
fn orders_off() {
    let Some(ctx) = TOSS.get().map(|t| t.ctx.clone()) else { return };
    if ctx.app.is_some() {
        tauri::async_runtime::spawn(async move {
            let _ = show_message_box(&ctx, stream::main_window(), "error", vec!["OK".into()], 0, Some("Error".into()), "error".into(), None).await;
        });
    }
}

fn watch_path() -> PathBuf {
    api::data_dir().join("watchlist.json")
}
fn read_watch(t: &Toss, legacy: Option<&std::path::Path>) -> Result<Value, ApiErr> {
    penny_core::watch_store::read_watch(&watch_path(), legacy, &watch_catalog(&t.ctx.root)).map(api::js_norm).map_err(|x| es(super::history_store::map_err(x)))
}
fn watch_save(t: &Toss, input: &Value) -> Result<Value, ApiErr> {
    let current = read_watch(t, None)?;
    let rev = |v: Option<&Value>| {
        let n = to_num(v);
        if n.is_nan() {
            0.0
        } else {
            n
        }
    };
    if rev(input.get("revision")) != rev(current.get("revision")) {
        return Err(e(l("ui.dc84beeee734")));
    }
    let Some(raw_items) = input.get("items").and_then(|v| v.as_array()).filter(|a| a.len() <= 500) else { return Err(e(l("ui.8b8b13f85a28"))) };
    let mut items = vec![];
    for item in raw_items {
        if item.is_null() || crate::ipc::is_undef(item) {
            return Err(es(format!("Cannot read properties of {} (reading 'symbol')", if item.is_null() { "null" } else { "undefined" })));
        }
        let sym_v = item.get("symbol").cloned().unwrap_or(undef());
        let symbol = js_trim(&str_or_empty(Some(&sym_v))).to_uppercase();
        let or_sym = |k: &str| -> String {
            match item.get(k).filter(|v| truthy(Some(v))) {
                Some(v) => js_string(v),
                None => {
                    if crate::ipc::is_undef(&sym_v) {
                        "undefined".into()
                    } else {
                        js_string(&sym_v)
                    }
                }
            }
        };
        let name = slice16(&or_sym("name"), 60);
        let label: String = or_sym("label").chars().take(4).collect();
        let color = item.get("color").and_then(|v| v.as_str()).filter(|c| COLORS.contains(c)).unwrap_or("none");
        let mut m = Map::new();
        m.insert("symbol".into(), json!(symbol));
        m.insert("name".into(), json!(name));
        m.insert("label".into(), json!(label));
        m.insert("color".into(), json!(color));
        if let Some(mk) = item.get("market").and_then(|v| v.as_str()).filter(|m| *m == "MACRO" || *m == "CRYPTO") {
            m.insert("market".into(), json!(mk));
        }
        items.push(m);
    }
    if items.iter().any(|i| !sym_ok(i["symbol"].as_str().unwrap_or(""), false)) {
        return Err(e(l("ui.5b82b8d45349")));
    }
    let mut names = Map::new();
    for c in COLORS {
        let v = input.get("names").and_then(|n| n.get(c)).filter(|v| truthy(Some(v))).map(js_string).unwrap_or_else(|| c.to_string());
        names.insert(c.into(), json!(slice16(&v, 30)));
    }
    let src: Vec<String> = match input.get("groupOrder") {
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str()).filter(|k| COLORS.contains(k)).map(String::from).collect(),
        _ => COLORS.iter().map(|s| s.to_string()).collect(),
    };
    let group_order = uniq(src.into_iter().chain(COLORS.iter().map(|s| s.to_string())).collect());
    let removed = uniq(match input.get("removedGroups") {
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str()).filter(|k| COLORS.contains(k)).map(String::from).collect(),
        _ => vec![],
    });
    let mut dedup: Vec<(String, Map<String, Value>)> = vec![];
    for i in items {
        let k = format!("{}|{}", i["symbol"].as_str().unwrap_or(""), i["color"].as_str().unwrap_or(""));
        match dedup.iter_mut().find(|x| x.0 == k) {
            Some(x) => x.1 = i,
            None => dedup.push((k, i)),
        }
    }
    let zero = |v: Option<&Value>| {
        let n = to_num(v);
        if n.is_nan() || n == 0.0 {
            0.0
        } else {
            n
        }
    };
    let saved = json!({
        "revision": num(rev(current.get("revision")) + 1.0),
        "items": dedup.into_iter().map(|x| Value::Object(x.1)).collect::<Vec<_>>(),
        "names": names,
        "groupOrder": group_order,
        "removedGroups": removed,
        "groupsVersion": num(js_max(0.0, zero(input.get("groupsVersion")))),
        "seededVersion": num(js_max(1.0, zero(input.get("seededVersion")))),
    });
    write_tmp_rename(&watch_path(), &api::compact(&saved))?;
    t.ctx.emit_all("watch:changed", vec![crate::ipc::wrap(saved.clone())]);
    if let Some(hook) = WATCH_HOOK.get() {
        let items: Vec<Value> = watch_projection(&saved);
        hook(items);
    }
    // relay-client `watchChanged` (the JS called it through the hook; the hook stays as an override)
    if WATCH_HOOK.get().is_none() {
        let items: Vec<Value> = watch_projection(&saved);
        super::relay_client::watch_changed(Some(&Value::Array(items)));
    }
    Ok(saved)
}

/// `market:history-remote` body
async fn history_remote(t: &Arc<Toss>, req: &Value, symbol: &str) -> Result<Value, ApiErr> {
    let floor = super::history_coverage::floor_of(now());
    if is_us(symbol) && t.alpaca.configured() {
        let r = t.alpaca.read_remote(&spread(req, vec![("symbol", json!(symbol))])).await?;
        let rows: Vec<Value> = r["bars"].as_array().cloned().unwrap_or_default().into_iter().filter(|b| to_num(b.get("time")) >= floor).collect();
        let base = to_num(r.get("baseSeconds"));
        if base == 60.0 {
            let candles: Vec<Value> = rows
                .iter()
                .map(|b| {
                    let f = |k: &str| js_num(to_num(b.get(k)));
                    let v = to_num(b.get("volume"));
                    json!({"timestamp": iso((to_num(b.get("time")) + 60.0) * 1000.0), "openPrice": f("open"), "highPrice": f("high"), "lowPrice": f("low"), "closePrice": f("close"), "volume": js_num(if v.is_nan() || v == 0.0 { 0.0 } else { v })})
                })
                .collect();
            t.warmup.persist_minutes(symbol, &candles).await?;
        } else if !rows.is_empty() {
            let bars: Vec<Value> = rows.iter().map(|b| json!([b["time"], b["open"], b["high"], b["low"], b["close"], b["volume"]])).collect();
            t.store.merge_rollup_bars(&json!({"symbol": symbol, "interval": if base == 900.0 { "15m" } else { "1h" }, "writer": "alpaca"}), &Value::Array(bars)).await.map_err(es)?;
        }
        return Ok(spread(&r, vec![("temporary", json!(rows.is_empty())), ("persisted", json!(!rows.is_empty()))]));
    }
    let b = to_num(req.get("before"));
    let mut before: Option<String> = if b.is_finite() { Some(iso((b + 59.0) * 1000.0)) } else { None };
    let interval = req.get("interval").and_then(|v| v.as_str()).unwrap_or("");
    let ratio = match interval {
        "1m" => 1.0,
        "3m" => 3.0,
        "5m" => 5.0,
        "15m" => 15.0,
        "30m" => 30.0,
        "1h" => 60.0,
        "2h" => 120.0,
        "4h" => 240.0,
        _ => 1.0,
    };
    let target = 1600f64.min(200f64.max(ratio * 2.0 + 32.0));
    let regular = req.get("sessionMode").and_then(|v| v.as_str()) == Some("regular");
    let kr = !is_us(symbol);
    let inside = |time: f64| -> bool {
        if !regular {
            return true;
        }
        match regular_minutes(time, kr) {
            Some(m) => m >= if kr { 540 } else { 570 } && m < if kr { 930 } else { 960 },
            None => false,
        }
    };
    let mut bars: Vec<Value> = vec![];
    let mut has_more = false;
    for _page in 0..(if regular { 24 } else { 8 }) {
        let mut q = json!({"symbol": symbol, "interval": "1m", "count": 200, "transient": true, "background": true});
        if let Some(bf) = &before {
            q["before"] = json!(bf);
        }
        // mock candles are shown, never stored
        let mock = mock_mode();
        let result = if mock { t.market_candles(q, false, true).await? } else { t.real_candles(q, true).await? };
        let candles = result.get("candles").and_then(|c| c.as_array()).cloned().unwrap_or_default();
        if !mock {
            t.warmup.persist_minutes(symbol, &candles).await?;
        }
        let rows: Vec<Value> = candles
            .iter()
            .map(|c| {
                let f = |k: &str| num(to_num(c.get(k)));
                json!({"time": num(parse_date(c.get("timestamp").and_then(|v| v.as_str()).unwrap_or("")) / 1000.0 - 60.0), "open": f("openPrice"), "high": f("highPrice"), "low": f("lowPrice"), "close": f("closePrice"), "volume": f("volume")})
            })
            .collect();
        has_more = !rows.is_empty() && truthy(result.get("nextBefore"));
        bars.extend(rows);
        if bars.iter().filter(|b| inside(to_num(b.get("time")))).count() as f64 >= target || !has_more {
            break;
        }
        let next = js_string(&result["nextBefore"]);
        if let Some(bf) = &before {
            if parse_date(&next) >= parse_date(bf) {
                return Err(e(l("ui.b3c5abc8c6f8")));
            }
        }
        before = Some(next);
    }
    bars.sort_by(|a, b| to_num(a.get("time")).partial_cmp(&to_num(b.get("time"))).unwrap_or(std::cmp::Ordering::Equal));
    let temporary = !bars.iter().any(|b| to_num(b.get("time")) >= super::history_coverage::floor_of(now()));
    Ok(json!({"bars": bars, "source": "toss", "temporary": temporary, "hasMore": has_more}))
}

/// toss-backend saveWatchlist -> watchChanged projection (non-MACRO items as sync items)
fn watch_projection(saved: &Value) -> Vec<Value> {
    saved["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i.get("market").and_then(|v| v.as_str()) != Some("MACRO"))
            .map(|i| {
                let sym = i["symbol"].as_str().unwrap_or("");
                let provider = if i.get("market").and_then(|v| v.as_str()) == Some("CRYPTO") { if sym.starts_with("KRW-") { "upbit" } else { "binance" } } else { "pc" };
                let color = i["color"].as_str().unwrap_or("none");
                let tags = if color != "none" && truthy(saved["names"].get(color)) { json!([saved["names"][color]]) } else { json!([]) };
                json!({"symbol": sym, "name": i["name"], "provider": provider, "tags": tags})
            })
            .collect()
}

/// For `lan_sync::set_toss_request` (phone `/market tossGet`): JS `tossRequest(args.path)` (no options).
/// Wire in main.rs: `lan_sync::set_toss_request(toss_backend::lan_toss_request())`.
pub fn lan_toss_request() -> Arc<dyn Fn(Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'static>> + Send + Sync> {
    Arc::new(|path: Value| {
        let fut = api::toss_request(js_string(&path), Value::Null);
        Box::pin(async move { fut.await.map_err(|e| e.message) })
    })
}
