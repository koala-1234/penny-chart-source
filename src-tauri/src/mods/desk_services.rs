//! Port of `desk-services.cjs`:
//! - the macro series glue (`rust-host/proxy/desk-services.cjs`): NY Fed rates, Treasury curves, userData/macro-<id>.json
//!   are `penny_core::desk_services`; this file hands them their localized texts and the series titles. No IPC channel of
//!   its own: `macro:series` belongs to toss-backend and market-widgets uses `macro_series` for its Treasury rows.
//!   Titles are resolved once, at first use (the JS computed MACRO_SERIES when the module loaded).
//! - `validateOrder` (`validate_order`) and the `OrderService` class (batch 10.6, agent `journal`). The class takes the
//!   same constructor hooks as the JS (`request`, `settings`, `confirm`, `audit`) plus what the JS reached through
//!   globals: the security lock (`app.openalgoSecurity.locked`), the clock (`Date.now`), `crypto.randomUUID` and the
//!   3.3.40 `ordersOff()` error box.
//!
//! SAFETY (real money): 3.3.40 switched real orders off: `place` / `cancel` throw `ordersOff()` before anything else. Here
//! that is `OrderHooks::orders_off = Some(box)`; every instance the app builds (`toss_backend::order_service`) sets it.
//! The rest of place/cancel (mock mode, liveOrdersEnabled, busy guard, one-use intent `used`, account check, AI
//! re-authorisation, confirmation, context re-check incl. the lock, audit lines) is ported line by line so that the
//! contract test can run it against the JS body with the switch removed (`__test:orders` with `ordersOn`: headless
//! harness + PENNY_S10_TEST only, fake `request` only). `orders_off: None` must never be combined with a real request.
//!
//! Known differences: `String(price)` uses `num_str` (JS Number#toString; `jsutil::js_num` prints 1e-7..1e-6 in plain
//! notation where JS uses the exponent form). TypeErrors the JS would throw on malformed broker answers are reported
//! with V8's text where cheap ("Cannot read properties of null (reading 'x')", "x.some is not a function").
use super::hub_common::{js_eq, truthy, ApiErr};
use super::main_locale::{l, t};
use super::market_common::msgs_json;
use crate::jsutil::js_string;
use penny_core::desk_services as core;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub use core::JsErr;

const STRINGS: [&str; 5] = ["ui.8a47e21f455b", "ui.7f9579922194", "ui.1652e76386b5", "ui.6d5e3d704fb9", "ui.5e035f9b0fe6"];
const TITLES: [(&str, &str); 13] = [
    ("EFFR", "ui.9f1f76cffede"),
    ("SOFR", "ui.53e0b3b11974"),
    ("OBFR", "ui.cab4573787c4"),
    ("US1M", "ui.022d201be197"),
    ("US3M", "ui.1327b7561bdb"),
    ("US6M", "ui.bcd2cde86e0e"),
    ("US1Y", "ui.462bf8233e39"),
    ("US2Y", "ui.6aa11c3f537a"),
    ("US5Y", "ui.794a7b01dcef"),
    ("US10Y", "ui.323330ade581"),
    ("US20Y", "ui.f06378e37a8f"),
    ("US30Y", "ui.eb38f842fd7c"),
    ("US10Y2Y", "ui.0034954f2292"),
];

/// `MACRO_SERIES` ({id: title}), as the module computed it at load.
pub fn macro_titles() -> &'static serde_json::Map<String, Value> {
    static T: OnceLock<serde_json::Map<String, Value>> = OnceLock::new();
    T.get_or_init(|| TITLES.iter().map(|(id, k)| (id.to_string(), Value::String(l(k)))).collect())
}

fn prepare() {
    core::set_strings(&msgs_json(&STRINGS));
    static TITLED: OnceLock<()> = OnceLock::new();
    TITLED.get_or_init(|| core::set_titles(&Value::Object(macro_titles().clone()).to_string()));
}

/// `macroSeries(id, dir, {limit=750, force=false})`
pub async fn macro_series(id: &str, dir: &Path, limit: f64, force: bool) -> Result<Value, JsErr> {
    prepare();
    core::macro_series(id, dir, limit, force).await
}

/// `downloadMacroHistory(dir)`
pub async fn download_macro_history(dir: &Path) -> Value {
    prepare();
    core::download_macro_history(dir).await
}

// ====================================================================== small JS helpers

pub type Fut<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// `obj.key` (undefined markers count as missing)
pub fn get<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.as_object().and_then(|m| m.get(k)).filter(|x| !crate::ipc::is_undef(x))
}
/// `String(x)` where x may be undefined
pub fn str_of(v: Option<&Value>) -> String {
    v.map(js_string).unwrap_or_else(|| "undefined".into())
}
/// a value or the undefined marker (object members the JS sets to `undefined`)
pub fn or_undef(v: Option<&Value>) -> Value {
    v.cloned().unwrap_or_else(crate::ipc::undef)
}
pub fn js_trim(s: &str) -> String {
    penny_core::app_preferences::jsjson::trim(s).to_string()
}
pub fn re(p: &'static str) -> regex::Regex {
    static C: OnceLock<Mutex<std::collections::HashMap<&'static str, regex::Regex>>> = OnceLock::new();
    C.get_or_init(Default::default).lock().unwrap().entry(p).or_insert_with(|| regex::Regex::new(p).unwrap()).clone()
}
/// `Number(x)`; undefined -> NaN
pub fn number_of(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(x) => super::sec_common::js_number(x),
    }
}
fn safe_integer(f: f64) -> bool {
    f.is_finite() && f.fract() == 0.0 && f.abs() <= 9007199254740991.0
}
/// `String(n)` for a JS number (Number#toString: plain for 1e-6 <= |n| < 1e21, exponent form otherwise).
pub fn num_str(f: f64) -> String {
    if !f.is_finite() || f == 0.0 {
        return crate::jsutil::js_num(f);
    }
    let a = f.abs();
    if (1e-6..1e21).contains(&a) {
        return format!("{f}");
    }
    let s = format!("{f:e}");
    let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
    let e: i32 = e.parse().unwrap_or(0);
    format!("{m}e{}{}", if e >= 0 { "+" } else { "-" }, e.abs())
}
/// `encodeURIComponent(s)`
pub fn encode_uri_component(s: &str) -> String {
    use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
    const SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'!').remove(b'~').remove(b'*').remove(b'\'').remove(b'(').remove(b')');
    utf8_percent_encode(s, SET).to_string()
}
/// "null" / "undefined" when reading a property of `v` would throw
pub fn nullish_name(v: &Value) -> Option<&'static str> {
    if v.is_null() {
        Some("null")
    } else if crate::ipc::is_undef(v) {
        Some("undefined")
    } else {
        None
    }
}
pub fn null_read(what: &str, key: &str) -> ApiErr {
    ApiErr::new(format!("Cannot read properties of {what} (reading '{key}')"))
}

// ====================================================================== validateOrder

/// `validateOrder(input)`: the order body sent to Toss, or the (localized) reason it is refused.
pub fn validate_order(input: &Value) -> Result<Value, String> {
    let symbol = js_trim(&if truthy(get(input, "symbol")) { js_string(&input["symbol"]) } else { String::new() }).to_uppercase();
    let quantity = number_of(get(input, "quantity"));
    let price = number_of(get(input, "price"));
    if symbol == "KOSPI" || symbol == "KOSDAQ" {
        return Err(l("ui.0f389ae93e85"));
    }
    if !re(r"^[0-9A-Z.\-]{1,20}$").is_match(&symbol) {
        return Err(l("ui.5b82b8d45349"));
    }
    let side = get(input, "side").and_then(Value::as_str).filter(|s| *s == "BUY" || *s == "SELL");
    let ot = get(input, "orderType").and_then(Value::as_str).filter(|s| *s == "LIMIT" || *s == "MARKET");
    let (Some(side), Some(ot)) = (side, ot) else { return Err(l("ui.b332f891e6ea")) };
    if !safe_integer(quantity) || quantity <= 0.0 {
        return Err(l("ui.bbc075143472"));
    }
    if ot == "LIMIT" && (!price.is_finite() || price <= 0.0) {
        return Err(l("ui.04f6aa5753f5"));
    }
    if ot == "LIMIT" {
        let decimal = num_str(price);
        if !re(r"^[0-9]+(\.[0-9]+)?$").is_match(&decimal) {
            return Err(l("ui.0ce479a858e4"));
        }
        let kr = re(r"^[0-9][0-9A-Z]{5}$").is_match(&symbol);
        let scale = decimal.split('.').nth(1).unwrap_or("").len();
        if kr && !safe_integer(price) {
            return Err(l("ui.21912621459e"));
        }
        if !kr && scale > (if price >= 1.0 { 2 } else { 4 }) {
            return Err(if price >= 1.0 { l("ui.babb37bd182c") } else { l("ui.0a97009024d7") });
        }
    }
    let seq = if truthy(get(input, "accountSeq")) { js_string(&input["accountSeq"]) } else { String::new() };
    if js_trim(&seq).is_empty() {
        return Err(l("ui.1eca1f23a0d7"));
    }
    let mut o = Map::new();
    o.insert("symbol".into(), json!(symbol));
    o.insert("side".into(), json!(side));
    o.insert("orderType".into(), json!(ot));
    o.insert("quantity".into(), json!(num_str(quantity)));
    if ot == "LIMIT" {
        o.insert("price".into(), json!(num_str(price)));
    }
    o.insert("timeInForce".into(), json!("DAY"));
    Ok(Value::Object(o))
}

// ====================================================================== OrderService

/// `request(path, options)`; `None` = the JS passed no options argument.
pub type RequestFn = Arc<dyn Fn(String, Option<Value>) -> Fut<Result<Value, ApiErr>> + Send + Sync>;
/// `confirm(order)` -> the answer (truthy = go)
pub type ConfirmFn = Arc<dyn Fn(Value) -> Fut<Result<Value, ApiErr>> + Send + Sync>;
/// `authorize()` given by ai-trading (checked before the confirmation and again right before sending)
pub type AuthorizeFn = Arc<dyn Fn() -> Fut<Result<(), ApiErr>> + Send + Sync>;

/// The constructor options and the globals the JS class used.
#[derive(Clone)]
pub struct OrderHooks {
    pub request: RequestFn,
    /// `settings()`: the raw toss settings object
    pub settings: Arc<dyn Fn() -> Value + Send + Sync>,
    pub confirm: ConfirmFn,
    pub audit: Arc<dyn Fn(&str, &Value) + Send + Sync>,
    /// 3.3.40 `ordersOff()`: shows the plain "error" box (not awaited). Some(_) for every instance of the app.
    pub orders_off: Option<Arc<dyn Fn() + Send + Sync>>,
    /// `require("electron").app?.openalgoSecurity?.locked`
    pub locked: Arc<dyn Fn() -> bool + Send + Sync>,
    /// `Date.now()`
    pub now: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// `crypto.randomUUID()`
    pub uuid: Arc<dyn Fn() -> String + Send + Sync>,
}

pub struct OrderService {
    h: OrderHooks,
    busy: AtomicBool,
    used: Mutex<HashSet<String>>,
    /// (at, clientId, rows)
    accounts_cache: Mutex<Option<(f64, Value, Value)>>,
}

/// `this.busy=false` when the guarded block ends (also on error / cancellation)
struct Busy<'a>(&'a AtomicBool);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// `accounts.some(a=>String(a.accountSeq)===String(seq))`
fn accounts_some(accounts: &Value, seq: Option<&Value>) -> Result<bool, ApiErr> {
    let Some(list) = accounts.as_array() else { return Err(ApiErr::new("accounts.some is not a function")) };
    let want = str_of(seq);
    for a in list {
        if let Some(w) = nullish_name(a) {
            return Err(null_read(w, "accountSeq"));
        }
        if str_of(get(a, "accountSeq")) == want {
            return Ok(true);
        }
    }
    Ok(false)
}

impl OrderService {
    pub fn new(h: OrderHooks) -> Arc<OrderService> {
        Arc::new(OrderService { h, busy: AtomicBool::new(false), used: Mutex::new(HashSet::new()), accounts_cache: Mutex::new(None) })
    }
    fn settings(&self) -> Value {
        (self.h.settings)()
    }
    /// `throw ordersOff()`
    fn off(&self) -> Option<ApiErr> {
        self.h.orders_off.as_ref().map(|f| {
            f();
            ApiErr::new("error")
        })
    }

    /// `accounts()`
    pub async fn accounts(&self) -> Result<Value, ApiErr> {
        let s = self.settings();
        if truthy(get(&s, "mockMode")) {
            return Ok(json!([{"accountSeq": "MOCK", "accountNo": "MOCK", "accountType": "모의"}]));
        }
        if let Some((at, cid, rows)) = self.accounts_cache.lock().unwrap().as_ref() {
            if js_eq(Some(cid), get(&s, "clientId")) && (self.h.now)() - at < 60000.0 {
                return Ok(rows.clone());
            }
        }
        let rows = (self.h.request)("/api/v1/accounts".into(), None).await?;
        let rows = if rows.is_array() {
            rows
        } else if let Some(w) = nullish_name(&rows) {
            return Err(null_read(w, "accounts"));
        } else {
            get(&rows, "accounts").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!([]))
        };
        *self.accounts_cache.lock().unwrap() = Some(((self.h.now)(), or_undef(get(&s, "clientId")), rows.clone()));
        Ok(rows)
    }

    /// `checkContext(before)`: nothing relevant changed while the user was looking at the confirmation.
    fn check_context(&self, before: &Value) -> Result<(), ApiErr> {
        if (self.h.locked)() {
            return Err(ApiErr::new(l("ui.e42ef4bafaf6")));
        }
        let now = self.settings();
        let changed = |k: &str| !js_eq(get(&now, k), get(before, k));
        if changed("mockMode") || changed("clientId") || changed("clientSecretEncrypted") || (!truthy(get(&now, "mockMode")) && !truthy(get(&now, "liveOrdersEnabled"))) {
            return Err(ApiErr::new(l("ui.9b9cbfe9c02b")));
        }
        Ok(())
    }

    /// `place(input, authorize)`
    pub async fn place(&self, input: &Value, authorize: Option<AuthorizeFn>) -> Result<Value, ApiErr> {
        if let Some(e) = self.off() {
            return Err(e);
        }
        let mut body = validate_order(input).map_err(ApiErr::new)?;
        let s = self.settings();
        if !truthy(get(&s, "mockMode")) && !truthy(get(&s, "liveOrdersEnabled")) {
            return Err(ApiErr::new(l("ui.d9b16e6677a6")));
        }
        if self.busy.load(Ordering::SeqCst) {
            return Err(ApiErr::new(l("ui.d93acb56d5b4")));
        }
        let intent = if truthy(get(input, "intentId")) { js_string(&input["intentId"]) } else { String::new() };
        if !re(r"(?i)^[a-z0-9-]{16,64}$").is_match(&intent) || self.used.lock().unwrap().contains(&intent) {
            return Err(ApiErr::new(l("ui.0064d45f4c43")));
        }
        self.busy.store(true, Ordering::SeqCst);
        let _busy = Busy(&self.busy);
        // JS `await this.accounts()` always yields once (even with a cached answer): other calls see `busy` meanwhile
        tokio::task::yield_now().await;
        let accounts = self.accounts().await?;
        if !accounts_some(&accounts, get(input, "accountSeq"))? {
            return Err(ApiErr::new(l("ui.35b81624506a")));
        }
        if let Some(a) = &authorize {
            a().await?;
        }
        let mut ask = Map::new();
        ask.insert("action".into(), json!("PLACE"));
        ask.insert("accountSeq".into(), or_undef(get(input, "accountSeq")));
        for (k, v) in body.as_object().unwrap() {
            ask.insert(k.clone(), v.clone());
        }
        ask.insert("mock".into(), or_undef(get(&s, "mockMode")));
        ask.insert("source".into(), if authorize.is_some() { json!("AI") } else { crate::ipc::undef() });
        let yes = (self.h.confirm)(Value::Object(ask)).await?;
        if !truthy(Some(&yes)) {
            return Ok(json!({"status": "CANCELLED"}));
        }
        self.used.lock().unwrap().insert(intent);
        let id: String = (self.h.uuid)().replace('-', "").chars().take(28).collect();
        let client_order_id = format!("oa-{id}");
        body["clientOrderId"] = json!(client_order_id);
        self.check_context(&s)?;
        if let Some(a) = &authorize {
            a().await?;
        }
        if truthy(get(&s, "mockMode")) {
            return Ok(json!({"status": "MOCK", "response": {"orderId": client_order_id}, "body": body}));
        }
        let mut detail = Map::new();
        detail.insert("clientOrderId".into(), json!(client_order_id));
        for (k, v) in body.as_object().unwrap() {
            detail.insert(k.clone(), v.clone());
        }
        (self.h.audit)("ORDER_REQUESTED", &Value::Object(detail));
        let opts = json!({"method": "POST", "account": true, "accountSeq": or_undef(get(input, "accountSeq")), "body": body});
        let sent = match (self.h.request)("/api/v1/orders".into(), Some(opts)).await {
            Ok(response) if nullish_name(&response).is_some() => Err(null_read(nullish_name(&response).unwrap(), "orderId")),
            Ok(response) => {
                (self.h.audit)("ORDER_SENT", &json!({"orderId": or_undef(get(&response, "orderId")), "clientOrderId": client_order_id}));
                Ok(response)
            }
            Err(e) => Err(e),
        };
        match sent {
            Ok(response) => Ok(json!({"status": "SENT", "response": response})),
            Err(e) => {
                (self.h.audit)("ORDER_RESULT_UNCERTAIN", &json!({"clientOrderId": client_order_id, "error": e.message}));
                Err(ApiErr::new(format!("{}{}", e.message, l("ui.de7a764e525f"))))
            }
        }
    }

    /// `orders(accountSeq, status='OPEN')`; `None` / undefined marker = undefined
    pub async fn orders(&self, account_seq: Option<&Value>, status: Option<&Value>) -> Result<Value, ApiErr> {
        let account_seq = account_seq.filter(|v| !crate::ipc::is_undef(v));
        let status = status.filter(|v| !crate::ipc::is_undef(v)).cloned().unwrap_or(json!("OPEN"));
        if !matches!(status.as_str(), Some("OPEN" | "CLOSED")) {
            return Err(ApiErr::new(l("ui.22c463916e23")));
        }
        if !truthy(account_seq) {
            return Err(ApiErr::new(l("ui.1eca1f23a0d7")));
        }
        if truthy(get(&self.settings(), "mockMode")) {
            return Ok(json!({"orders": []}));
        }
        (self.h.request)("/api/v1/orders".into(), Some(json!({"account": true, "accountSeq": account_seq.unwrap(), "query": {"status": status, "limit": 100}}))).await
    }

    /// `cancel(input, authorize)`
    pub async fn cancel(&self, input: &Value, authorize: Option<AuthorizeFn>) -> Result<Value, ApiErr> {
        if let Some(e) = self.off() {
            return Err(e);
        }
        let s = self.settings();
        if self.busy.load(Ordering::SeqCst) {
            return Err(ApiErr::new(l("ui.b942413ece6a")));
        }
        if !truthy(get(&s, "mockMode")) && !truthy(get(&s, "liveOrdersEnabled")) {
            return Err(ApiErr::new(l("ui.dd3679c8a312")));
        }
        if !truthy(get(input, "orderId")) || !truthy(get(input, "accountSeq")) {
            return Err(ApiErr::new(l("ui.5b12237421c9")));
        }
        self.busy.store(true, Ordering::SeqCst);
        let _busy = Busy(&self.busy);
        // JS `await this.accounts()` always yields once (even with a cached answer): other calls see `busy` meanwhile
        tokio::task::yield_now().await;
        let accounts = self.accounts().await?;
        if !accounts_some(&accounts, get(input, "accountSeq"))? {
            return Err(ApiErr::new(l("ui.35b81624506a")));
        }
        let list = self.orders(get(input, "accountSeq"), None).await?;
        let orders = if list.is_array() {
            list.clone()
        } else if let Some(w) = nullish_name(&list) {
            return Err(null_read(w, "orders"));
        } else {
            get(&list, "orders").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!([]))
        };
        let Some(orders) = orders.as_array() else { return Err(ApiErr::new("orders.find is not a function")) };
        let want = str_of(get(input, "orderId"));
        let mut order = None;
        for o in orders {
            if let Some(w) = nullish_name(o) {
                return Err(null_read(w, "orderId"));
            }
            if str_of(get(o, "orderId")) == want {
                order = Some(o.clone());
                break;
            }
        }
        if order.is_none() && !truthy(get(&self.settings(), "mockMode")) {
            return Err(ApiErr::new(l("ui.1e15593788be")));
        }
        if let Some(a) = &authorize {
            a().await?;
        }
        let mut ask = Map::new();
        ask.insert("action".into(), json!("CANCEL"));
        if let Some(o) = input.as_object() {
            for (k, v) in o {
                ask.insert(k.clone(), v.clone());
            }
        }
        ask.insert("symbol".into(), or_undef(order.as_ref().and_then(|o| get(o, "symbol"))));
        ask.insert("mock".into(), or_undef(get(&self.settings(), "mockMode")));
        ask.insert("source".into(), if authorize.is_some() { json!("AI") } else { crate::ipc::undef() });
        let yes = (self.h.confirm)(Value::Object(ask)).await?;
        if !truthy(Some(&yes)) {
            return Ok(json!({"status": "CANCELLED"}));
        }
        self.check_context(&s)?;
        if let Some(a) = &authorize {
            a().await?;
        }
        if truthy(get(&s, "mockMode")) {
            return Ok(json!({"status": "MOCK"}));
        }
        let path = format!("/api/v1/orders/{}/cancel", encode_uri_component(&str_of(get(input, "orderId"))));
        let opts = json!({"method": "POST", "account": true, "accountSeq": or_undef(get(input, "accountSeq")), "body": {}});
        match (self.h.request)(path, Some(opts)).await {
            Ok(response) => {
                (self.h.audit)("ORDER_CANCEL_SENT", &json!({"orderId": or_undef(get(input, "orderId"))}));
                Ok(json!({"status": "SENT", "response": response}))
            }
            Err(e) => {
                (self.h.audit)("ORDER_CANCEL_UNCERTAIN", &json!({"orderId": or_undef(get(input, "orderId")), "error": e.message}));
                Err(ApiErr::new(format!("{}{}", e.message, l("ui.f39485f7fb59"))))
            }
        }
    }
}

// ====================================================================== the confirmation dialog of registerToss

/// The `confirm` hook registerToss gives its OrderService: shows (and focuses) the main window and asks with a
/// question box; true only for the first button. Host function (main.rs has the AppHandle and the main window id).
/// Unreachable while orders are off (3.3.40) but kept for when they come back.
pub async fn toss_confirm_dialog(app: &tauri::AppHandle, main_win: Option<u64>, order: &Value) -> bool {
    use tauri::Manager as _;
    use tauri_plugin_dialog::{DialogExt as _, MessageDialogButtons, MessageDialogKind, MessageDialogResult};
    let (title, message, detail, first, second) = confirm_texts(order);
    let win = main_win.and_then(|w| app.get_webview_window(&crate::wins::label(w)));
    if let Some(w) = &win {
        if !w.is_visible().unwrap_or(true) {
            let _ = w.show();
        }
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
    let app = app.clone();
    let text = format!("{message}\n\n{detail}");
    let b0 = first.clone();
    tokio::task::spawn_blocking(move || {
        // Electron type 'question' has no Tauri kind; toss_backend::show_message_box shows questions as warnings too.
        let mut d = app.dialog().message(text).kind(MessageDialogKind::Warning).buttons(MessageDialogButtons::OkCancelCustom(first, second)).title(title);
        if let Some(w) = &win {
            d = d.parent(w);
        }
        matches!(d.blocking_show_with_result(), MessageDialogResult::Custom(label) if label == b0)
    })
    .await
    .unwrap_or(false)
}

/// (title, message, detail, first button, cancel button) of the registerToss confirmation, as the JS builds them.
pub fn confirm_texts(order: &Value) -> (String, String, String, String, String) {
    let cancel = get(order, "action").and_then(Value::as_str) == Some("CANCEL");
    let action = if cancel {
        l("ui.9019a1d4df58")
    } else if get(order, "side").and_then(Value::as_str) == Some("BUY") {
        l("ui.31e4d31e38e4")
    } else {
        l("ui.62a65c169fe6")
    };
    let symbol = str_of(get(order, "symbol"));
    let detail = if cancel {
        let sym = if truthy(get(order, "symbol")) { symbol.clone() } else { String::new() };
        t("ui.820fba341d00", &[("p0", str_of(get(order, "orderId"))), ("p1", sym)])
    } else {
        let p2 = if get(order, "orderType").and_then(Value::as_str) == Some("MARKET") {
            l("ui.528e860b9fe1")
        } else {
            let raw = if truthy(get(order, "symbol")) { symbol.clone() } else { String::new() };
            let kr = re(r"(?i)^[0-9][0-9A-Z]{5}$").is_match(&js_trim(&raw));
            format!("{}{} {}", l("ui.0b3237219806"), str_of(get(order, "price")), if kr { "KRW" } else { "USD" })
        };
        t("ui.76fb6a52bdd8", &[("p0", symbol.clone()), ("p1", str_of(get(order, "quantity"))), ("p2", p2)])
    };
    let mock = truthy(get(order, "mock"));
    let first = if mock { l("ui.f155c805aa64") } else { format!("{action}{}", l("ui.508fb484c36c")) };
    let title = if mock { l("ui.8df9357fc00d") } else { format!("{}{action}{}", l("ui.49bdb82cea87"), l("ui.a70bda4a8753")) };
    let message = format!(
        "{}{action}{}{}",
        if get(order, "source").and_then(Value::as_str) == Some("AI") { l("ui.f7c993caeb40") } else { String::new() },
        l("ui.1c4a742f64b8"),
        str_of(get(order, "accountSeq"))
    );
    (title, message, detail, first, l("ui.1a7f31cadb8c"))
}

// ====================================================================== headless harness confirmation

/// Scripted stand-in for the dialog in the headless harness: answers from the queue set by `set_harness_confirm`
/// (false when empty); every asked order is logged.
static HARNESS_CONFIRM: Mutex<(Vec<Value>, Vec<Value>)> = Mutex::new((Vec::new(), Vec::new()));
pub fn set_harness_confirm(answers: Vec<Value>) {
    let mut g = HARNESS_CONFIRM.lock().unwrap();
    g.0 = answers;
    g.1.clear();
}
pub fn harness_confirm(order: Value) -> Value {
    let mut g = HARNESS_CONFIRM.lock().unwrap();
    g.1.push(order);
    if g.0.is_empty() {
        json!(false)
    } else {
        g.0.remove(0)
    }
}
pub fn harness_confirm_log() -> Vec<Value> {
    HARNESS_CONFIRM.lock().unwrap().1.clone()
}
