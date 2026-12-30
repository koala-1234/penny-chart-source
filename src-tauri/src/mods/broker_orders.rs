//! Port of `broker-orders.cjs`: Korean domestic stock cash orders through 한국투자 · 키움 · LS.
//!
//! 3.3.40 (user): real orders are switched off. `place` and `cancel` fail with the plain "error" (and show the plain
//! error box in the app) before any order logic runs, exactly like the JS `throw ordersOff()`; nothing is ever sent.
//! The order logic behind that line (every safeguard of the JS: live-orders flag per broker, security lock, one order
//! at a time per broker, single-use intent ids, per-order amount limit with the market-order margin, confirmation
//! dialog, settings fingerprint unchanged after the dialog, "uncertain" results never retried, audit log) is kept as
//! `place_unreachable` / `cancel_unreachable`: no channel and no app path calls them. Only the contract harness
//! (`PENNY_S10_TEST=1`, no app, every request to the local fake broker) runs them, to prove they match the JS bodies.
//! The read-only parts (`accounts`, `openOrders`) work as in JS.
//!
//! Exports: `ORDER_PROVIDERS` (`order_provider`), `DEFAULT_LIMIT_KRW`, `validate_broker_order`, `estimate_amount`,
//! the per-broker request builders (`adapter_*`), `OrderService`.
//! Differences: the confirmation dialog does not restore / focus the owner window first (host window ops, 10.7).
use super::broker_common::{self as bc, n, or, s, truthy, BoxFut, Clock};
use super::broker_engine::{BrokerEngine, R};
use super::main_locale::l;
use serde_json::{json, Map, Value};
use sha2::Digest as _;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

pub const DEFAULT_LIMIT_KRW: f64 = 1_000_000.0;
const MARKET_MARGIN: f64 = 1.3;

/// `ORDER_PROVIDERS[p]` -> (name, demo, needsAccount)
pub fn order_provider(p: &str) -> Option<(String, bool, bool)> {
    match p {
        "kis" => Some((l("ui.e0d5b0d362bd"), true, true)),
        "kiwoom" => Some((l("ui.44ede0465026"), true, false)),
        "ls" => Some((l("ui.d7b8ca5b1613"), false, false)),
        _ => None,
    }
}
pub const ORDER_IDS: [&str; 3] = ["kis", "kiwoom", "ls"];

fn kst_date(ms: f64) -> R<String> {
    Ok(bc::kst_day(ms)?.replace('-', ""))
}
/// `num(v)`: Number(String(v ?? '').replace(/,/g,'').trim()), null unless finite
fn numv(v: Option<&Value>) -> Value {
    let t = match v {
        None | Some(Value::Null) => String::new(),
        x => s(x),
    };
    let x = n(Some(&json!(bc::trim(&t.replace(',', "")))));
    if x.is_finite() {
        bc::num(x)
    } else {
        Value::Null
    }
}
/// `text(v)`: String(v ?? '').trim()
fn text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        x => bc::trim(&s(x)),
    }
}
fn safe_int(x: f64) -> bool {
    x.is_finite() && x.fract() == 0.0 && x.abs() <= 9_007_199_254_740_991.0
}
fn strip_a(t: &str) -> String {
    let b = t.as_bytes();
    if b.len() > 1 && b[0] == b'A' && b[1].is_ascii_digit() {
        t[1..].to_string()
    } else {
        t.to_string()
    }
}

/// `validateBrokerOrder(input)`
pub fn validate_broker_order(input: &Value) -> R<Value> {
    let symbol = strip_a(&text(input.get("symbol")).to_uppercase());
    if !bc::is_kr_code(&symbol) {
        return Err(l("ui.d15b2b32af92"));
    }
    let side = input.get("side").and_then(Value::as_str).filter(|x| *x == "BUY" || *x == "SELL").ok_or_else(|| l("ui.a991d8b7d320"))?;
    let ot = input.get("orderType").and_then(Value::as_str).filter(|x| *x == "LIMIT" || *x == "MARKET").ok_or_else(|| l("ui.3e3fbba19515"))?;
    let q = n(input.get("quantity"));
    if !safe_int(q) || q <= 0.0 || q > 1_000_000.0 {
        return Err(l("ui.bbc075143472"));
    }
    let mut o = Map::new();
    o.insert("symbol".into(), json!(symbol));
    o.insert("side".into(), json!(side));
    o.insert("orderType".into(), json!(ot));
    o.insert("quantity".into(), bc::num(q));
    if ot == "LIMIT" {
        let price = n(input.get("price"));
        if !safe_int(price) || price <= 0.0 {
            return Err(l("ui.5e5eff7d9319"));
        }
        o.insert("price".into(), bc::num(price));
    }
    Ok(Value::Object(o))
}
/// `estimateAmount(order, referencePrice)`
pub fn estimate_amount(order: &Value, reference: Option<&Value>) -> R<f64> {
    if order.get("orderType") == Some(&json!("LIMIT")) {
        return Ok(n(order.get("price")) * n(order.get("quantity")));
    }
    let r = n(reference);
    if !r.is_finite() || r <= 0.0 {
        return Err(l("ui.c3df5a0e6732"));
    }
    Ok((r * MARKET_MARGIN).ceil() * n(order.get("quantity")))
}

fn acct_parts(p: &Value) -> (String, String) {
    let a = s(Some(p.get("accountNumber").unwrap_or(&json!(""))));
    (crate::jsutil::slice16(&a, 8), super::broker_engine::slice_range(&a, 8, usize::MAX))
}
/// `ADAPTERS[p].place(order, profile)` -> {path, tr, body}
pub fn adapter_place(p: &str, o: &Value, prof: &Value) -> Value {
    let market = o.get("orderType") == Some(&json!("MARKET"));
    let buy = o.get("side") == Some(&json!("BUY"));
    let qty = o.get("quantity").cloned().unwrap_or(Value::Null);
    let price = o.get("price").cloned().unwrap_or(Value::Null);
    match p {
        "kis" => {
            let demo = truthy(prof.get("demo"));
            let (cano, prdt) = acct_parts(prof);
            json!({"path": "/uapi/domestic-stock/v1/trading/order-cash", "tr": format!("{}{}", if demo { "V" } else { "T" }, if buy { "TTC0012U" } else { "TTC0011U" }),
                "body": {"CANO": cano, "ACNT_PRDT_CD": prdt, "PDNO": o.get("symbol"), "ORD_DVSN": if market { "01" } else { "00" }, "ORD_QTY": s(Some(&qty)), "ORD_UNPR": if market { "0".to_string() } else { s(o.get("price")) },
                    "EXCG_ID_DVSN_CD": "KRX", "SLL_TYPE": if o.get("side") == Some(&json!("SELL")) { "01" } else { "" }, "CNDT_PRIC": ""}})
        }
        "kiwoom" => json!({"path": "/api/dostk/ordr", "tr": if buy { "kt10000" } else { "kt10001" },
            "body": {"dmst_stex_tp": "KRX", "stk_cd": o.get("symbol"), "ord_qty": s(Some(&qty)), "ord_uv": if market { String::new() } else { s(o.get("price")) }, "trde_tp": if market { "3" } else { "0" }, "cond_uv": ""}}),
        _ => json!({"path": "/stock/order", "tr": "CSPAT00601",
            "body": {"CSPAT00601InBlock1": {"IsuNo": format!("A{}", s(o.get("symbol"))), "OrdQty": qty, "OrdPrc": if market { json!(0) } else { price }, "BnsTpCode": if buy { "2" } else { "1" }, "OrdprcPtnCode": if market { "03" } else { "00" }, "MgntrnCode": "000", "LoanDt": "", "OrdCndiTpCode": "0"}}}),
    }
}
/// `ADAPTERS[p].placed(data)`
pub fn adapter_placed(p: &str, d: &Value) -> Value {
    let g = |v: Option<&Value>, k: &str| v.and_then(|x| x.as_object()).and_then(|m| m.get(k)).cloned();
    match p {
        "kis" => {
            let out = or(d.get("output"), None).cloned().unwrap_or(json!({}));
            json!({"orderNo": text(out.get("ODNO")), "branch": text(out.get("KRX_FWDG_ORD_ORGNO")), "time": text(out.get("ORD_TMD"))})
        }
        "kiwoom" => json!({"orderNo": text(d.get("ord_no"))}),
        _ => json!({"orderNo": text(g(d.get("CSPAT00601OutBlock2"), "OrdNo").as_ref())}),
    }
}
/// `ADAPTERS[p].cancel(target, profile)`
pub fn adapter_cancel(p: &str, o: &Value, prof: &Value) -> Value {
    match p {
        "kis" => {
            let demo = truthy(prof.get("demo"));
            let (cano, prdt) = acct_parts(prof);
            json!({"path": "/uapi/domestic-stock/v1/trading/order-rvsecncl", "tr": format!("{}TTC0013U", if demo { "V" } else { "T" }),
                "body": {"CANO": cano, "ACNT_PRDT_CD": prdt, "KRX_FWDG_ORD_ORGNO": o.get("branch"), "ORGN_ODNO": o.get("orderNo"), "ORD_DVSN": "00", "RVSE_CNCL_DVSN_CD": "02", "ORD_QTY": "0", "ORD_UNPR": "0", "QTY_ALL_ORD_YN": "Y", "EXCG_ID_DVSN_CD": "KRX"}})
        }
        "kiwoom" => json!({"path": "/api/dostk/ordr", "tr": "kt10003", "body": {"dmst_stex_tp": "KRX", "orig_ord_no": o.get("orderNo"), "stk_cd": o.get("symbol"), "cncl_qty": "0"}}),
        _ => json!({"path": "/stock/order", "tr": "CSPAT00801", "body": {"CSPAT00801InBlock1": {"OrgOrdNo": bc::num(n(o.get("orderNo"))), "IsuNo": format!("A{}", s(o.get("symbol"))), "OrdQty": o.get("remaining")}}}),
    }
}
/// `ADAPTERS[p].open(profile, now)`
pub fn adapter_open(p: &str, prof: &Value, now: f64) -> R<Value> {
    Ok(match p {
        "kis" => {
            let day = kst_date(now)?;
            let demo = truthy(prof.get("demo"));
            let (cano, prdt) = acct_parts(prof);
            let mut q = json!({"CANO": cano, "ACNT_PRDT_CD": prdt, "INQR_STRT_DT": day, "INQR_END_DT": day, "SLL_BUY_DVSN_CD": "00", "INQR_DVSN": "00", "PDNO": "", "CCLD_DVSN": "02", "ORD_GNO_BRNO": "", "ODNO": "", "INQR_DVSN_3": "00", "INQR_DVSN_1": "", "CTX_AREA_FK100": "", "CTX_AREA_NK100": ""});
            if !demo {
                q["EXCG_ID_DVSN_CD"] = json!("KRX");
            }
            json!({"path": "/uapi/domestic-stock/v1/trading/inquire-daily-ccld", "tr": format!("{}TTC0081R", if demo { "V" } else { "T" }), "method": "GET", "query": q})
        }
        "kiwoom" => json!({"path": "/api/dostk/acnt", "tr": "ka10075", "body": {"all_stk_tp": "0", "trde_tp": "0", "stk_cd": "", "stex_tp": "0"}}),
        _ => json!({"path": "/stock/accno", "tr": "t0425", "body": {"t0425InBlock": {"expcode": "", "chegb": "2", "medosu": "0", "sortgb": "2", "cts_ordno": ""}}}),
    })
}
fn side_of(t: &str) -> &'static str {
    if t.contains("매수") {
        "BUY"
    } else if t.contains("매도") {
        "SELL"
    } else {
        ""
    }
}
fn remaining_ok(r: &Value) -> bool {
    !r["orderNo"].as_str().unwrap_or("").is_empty() && (r["remaining"].is_null() || r["remaining"].as_f64().is_some_and(|x| x > 0.0))
}
/// `ADAPTERS[p].rows(data)`
pub fn adapter_rows(p: &str, d: &Value) -> Vec<Value> {
    let list = |k: &str| d.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    match p {
        "kis" => list("output1")
            .iter()
            .map(|r| {
                let side = match r.get("sll_buy_dvsn_cd") {
                    Some(Value::String(x)) if x == "02" => "BUY",
                    Some(Value::String(x)) if x == "01" => "SELL",
                    _ => "",
                };
                json!({"orderNo": text(r.get("odno")), "branch": text(r.get("ord_gno_brno")), "symbol": text(r.get("pdno")), "name": text(r.get("prdt_name")), "side": side,
                    "quantity": numv(r.get("ord_qty")), "remaining": numv(r.get("rmn_qty")), "price": numv(r.get("ord_unpr")), "cancelled": r.get("cncl_yn") == Some(&json!("Y"))})
            })
            .filter(|r| remaining_ok(r) && r["cancelled"] == json!(false))
            .collect(),
        "kiwoom" => list("oso")
            .iter()
            .map(|r| {
                let st = s(or(r.get("io_tp_nm"), r.get("trde_tp")));
                json!({"orderNo": text(r.get("ord_no")), "symbol": strip_a(&text(r.get("stk_cd"))), "name": text(r.get("stk_nm")), "side": side_of(&st),
                    "quantity": numv(r.get("ord_qty")), "remaining": numv(r.get("oso_qty")), "price": numv(r.get("ord_pric"))})
            })
            .filter(remaining_ok)
            .collect(),
        _ => list("t0425OutBlock1")
            .iter()
            .map(|r| {
                json!({"orderNo": text(r.get("ordno")), "symbol": strip_a(&text(r.get("expcode"))), "name": "", "side": side_of(&s(r.get("medosu"))),
                    "quantity": numv(r.get("qty")), "remaining": numv(r.get("ordrem")), "price": numv(r.get("price"))})
            })
            .filter(remaining_ok)
            .collect(),
    }
}
/// `ADAPTERS[p].ok(data)`
pub fn adapter_ok(p: &str, d: &Value) -> bool {
    let g = |k: &str, j: &str| d.get(k).and_then(|x| x.as_object()).and_then(|m| m.get(j)).cloned();
    match p {
        "kis" => s(d.get("rt_cd")) == "0",
        "kiwoom" => d.get("return_code").is_none() || n(d.get("return_code")) == 0.0,
        _ => {
            let c = text(d.get("rsp_cd"));
            c.is_empty() || c.bytes().all(|b| b == b'0') || n(g("CSPAT00601OutBlock2", "OrdNo").as_ref()) > 0.0 || n(g("CSPAT00801OutBlock2", "OrdNo").as_ref()) > 0.0
        }
    }
}
/// `ADAPTERS[p].message(data)`
pub fn adapter_message(p: &str, d: &Value) -> String {
    match p {
        "kis" => {
            let m = text(d.get("msg1"));
            if m.is_empty() {
                text(d.get("msg_cd"))
            } else {
                m
            }
        }
        "kiwoom" => text(d.get("return_msg")),
        _ => text(d.get("rsp_msg")),
    }
}

/// A send failure: `rejected` = the JS OrderRejected (the broker said no); otherwise the result is uncertain or unsent.
#[derive(Debug, Clone)]
pub struct SendErr {
    pub message: String,
    pub rejected: bool,
}

pub type EngineFn = Arc<dyn Fn(&str) -> R<Arc<BrokerEngine>> + Send + Sync>;
pub type ProfileFn = Arc<dyn Fn(&str) -> Value + Send + Sync>;
pub type ConfirmFn = Arc<dyn Fn(Value) -> BoxFut<bool> + Send + Sync>;
pub type AuditFn = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// `BrokerOrderService`
pub struct OrderService {
    engine: EngineFn,
    profile: ProfileFn,
    confirm: ConfirmFn,
    audit: AuditFn,
    clock: Clock,
    locked: Arc<dyn Fn() -> bool + Send + Sync>,
    busy: Mutex<HashSet<String>>,
    used: Mutex<HashSet<String>>,
}

impl OrderService {
    pub fn new(engine: EngineFn, profile: ProfileFn, confirm: ConfirmFn, audit: AuditFn, clock: Option<Clock>, locked: Arc<dyn Fn() -> bool + Send + Sync>) -> OrderService {
        OrderService { engine, profile, confirm, audit, clock: clock.unwrap_or_else(bc::system_clock), locked, busy: Mutex::new(HashSet::new()), used: Mutex::new(HashSet::new()) }
    }
    /// `check(p)` -> the profile
    pub fn check(&self, p: &str) -> R<Value> {
        let Some((name, _, needs_account)) = order_provider(p) else { return Err(l("ui.5d71b14b38df")) };
        let c = (self.profile)(p);
        if !truthy(c.get("appKey")) || !truthy(c.get("appSecret")) {
            return Err(format!("{name}{}", l("ui.1a8c3b802792")));
        }
        let a = if truthy(c.get("accountNumber")) { s(c.get("accountNumber")) } else { String::new() };
        if needs_account && !(a.len() == 10 && a.bytes().all(|b| b.is_ascii_digit())) {
            return Err(l("ui.bc2580953b23"));
        }
        Ok(c)
    }
    /// `fingerprint(c)`: sha256 of what decides where an order goes
    pub fn fingerprint(&self, c: &Value) -> String {
        let a = |k: &str| c.get(k).cloned().unwrap_or(Value::Null);
        let acct = or(c.get("accountNumber"), Some(&json!(""))).cloned().unwrap();
        let max = or(c.get("maxOrderKrw"), Some(&json!(0))).cloned().unwrap();
        let text = bc::stringify(&json!([a("appKey"), a("appSecret"), acct, truthy(c.get("demo")), truthy(c.get("liveOrders")), max]));
        super::sec_common::hex(&sha2::Sha256::digest(text.as_bytes()))
    }
    /// `mode(p)` -> {demo, live, limitKrw}
    pub fn mode(&self, p: &str) -> Value {
        let c = (self.profile)(p);
        let demo = truthy(c.get("demo")) && order_provider(p).map(|x| x.1).unwrap_or(false);
        let m = n(c.get("maxOrderKrw"));
        json!({"demo": demo, "live": !demo && truthy(c.get("liveOrders")), "limitKrw": bc::num(if m > 0.0 { m } else { DEFAULT_LIMIT_KRW })})
    }
    /// `account(p)` -> {provider, accountId, label, demo}
    pub fn account(&self, p: &str) -> R<Value> {
        let c = self.check(p)?;
        let m = self.mode(p);
        let a = if truthy(c.get("accountNumber")) { s(c.get("accountNumber")) } else { String::new() };
        let tail = if !a.is_empty() { format!("{}{}", l("ui.196377952a54"), super::broker_engine::slice_range(&a, 4, 8)) } else { l("ui.cc9525aa4b60") };
        let demo = m["demo"].as_bool().unwrap_or(false);
        Ok(json!({"provider": p, "accountId": format!("{p}-linked"), "label": format!("{}{tail}{}", order_provider(p).unwrap().0, if demo { l("ui.0dc1d57fdb1c") } else { String::new() }), "demo": demo}))
    }
    /// `send(p, req, kind)`: one request, never retried
    pub async fn send(&self, p: &str, req: &Value, kind: &str) -> Result<Value, SendErr> {
        let plain = |m: String| SendErr { message: m, rejected: false };
        let e = (self.engine)(p).map_err(plain)?;
        let token = e.access_token().await.map_err(plain)?; // may fetch a token: nothing has been sent yet
        let mut h: Vec<(String, String)> = vec![("Content-Type".into(), "application/json; charset=utf-8".into()), ("Authorization".into(), format!("Bearer {token}"))];
        let tr = s(req.get("tr"));
        match p {
            "kis" => {
                h.push(("appkey".into(), e.ps("appKey")));
                h.push(("appsecret".into(), e.ps("appSecret")));
                h.push(("tr_id".into(), tr));
                h.push(("custtype".into(), "P".into()));
            }
            "kiwoom" => {
                h.push(("api-id".into(), tr));
                h.push(("cont-yn".into(), "N".into()));
                h.push(("next-key".into(), String::new()));
            }
            "ls" => {
                h.push(("tr_cd".into(), tr));
                h.push(("tr_cont".into(), "N".into()));
                h.push(("tr_cont_key".into(), String::new()));
            }
            _ => {}
        }
        let url = bc::with_query(&format!("{}{}", e.base(), s(req.get("path"))), req.get("query"));
        let method = req.get("method").filter(|v| truthy(Some(v))).map(|v| s(Some(v))).unwrap_or_else(|| "POST".into());
        let body = if method == "POST" { Some(bc::stringify(or(req.get("body"), Some(&json!({}))).unwrap()).into_bytes()) } else { None };
        let res = bc::fetch(&method, &url, h, body, if kind == "read" { 15000 } else { 20000 }).await.map_err(|_| plain(l("ui.240c291d14a1")))?;
        let data = res.json().map_err(|_| plain(format!("{}{}).", l("ui.4c2f5161fcbf"), res.status)))?;
        if !res.ok() || !adapter_ok(p, &data) {
            let m = adapter_message(p, &data);
            let m = e.redact(&if m.is_empty() { format!("HTTP {}", res.status) } else { m });
            let m = if m.is_empty() { l("ui.c7263d129f25") } else { m };
            return Err(SendErr { message: format!("{}: {m}", order_provider(p).unwrap().0), rejected: true });
        }
        Ok(data)
    }
    /// `openOrders(p)` -> {orders}
    pub async fn open_orders(&self, p: &str) -> R<Value> {
        let c = self.check(p)?;
        Ok(json!({"orders": self.list_open(p, &c).await?}))
    }
    async fn list_open(&self, p: &str, c: &Value) -> R<Vec<Value>> {
        let req = adapter_open(p, c, (self.clock)())?;
        let d = self.send(p, &req, "read").await.map_err(|e| e.message)?;
        Ok(adapter_rows(p, &d))
    }
    /// `place(input)`: real orders are off (3.3.40). Always the plain "error"; the app shows the plain error box.
    pub async fn place(&self, ctx: &crate::ipc::Ctx, _input: &Value) -> R<Value> {
        Err(orders_off(ctx))
    }
    /// `cancel(input)`: real orders are off (3.3.40).
    pub async fn cancel(&self, ctx: &crate::ipc::Ctx, _input: &Value) -> R<Value> {
        Err(orders_off(ctx))
    }

    /// The JS `place` body behind `throw ordersOff()`. Unreachable from the app (see the module doc); contract tests only.
    pub async fn place_unreachable(&self, input: &Value) -> R<Value> {
        let p = s(input.get("provider"));
        let before = self.check(&p)?;
        let m = self.mode(&p);
        let (name, _, _) = order_provider(&p).unwrap();
        let demo = m["demo"].as_bool().unwrap_or(false);
        if (self.locked)() {
            return Err(l("ui.e42ef4bafaf6"));
        }
        if !demo && !m["live"].as_bool().unwrap_or(false) {
            return Err(format!("{name}{}{name}{}", l("ui.1d964ef09bc0"), l("ui.fdf9c3d51cbf")));
        }
        if self.busy.lock().unwrap().contains(&p) {
            return Err(l("ui.d93acb56d5b4"));
        }
        let intent = text(input.get("intentId"));
        let intent_ok = (16..=64).contains(&intent.len()) && intent.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !intent_ok || self.used.lock().unwrap().contains(&intent) {
            return Err(l("ui.0064d45f4c43"));
        }
        let order = validate_broker_order(input)?;
        let amount = estimate_amount(&order, input.get("referencePrice"))?;
        let limit = n(m.get("limitKrw"));
        if amount > limit {
            return Err(format!("{}{}{}{}{}", l("ui.7724f71529d5"), bc::ko(limit), l("ui.f005ef14d5e8"), bc::ko(amount), l("ui.cabd30f44d94")));
        }
        self.busy.lock().unwrap().insert(p.clone());
        let r = async {
            let account = self.account(&p)?;
            let print = self.fingerprint(&before);
            let mut ask = json!({"action": "PLACE", "provider": p, "broker": name, "account": account["label"], "demo": demo, "amount": bc::num(amount)});
            for (k, v) in order.as_object().unwrap() {
                ask[k] = v.clone();
            }
            if let Some(src) = input.get("source") {
                ask["source"] = src.clone();
            }
            if !(self.confirm)(ask).await {
                return Ok(json!({"status": "CANCELLED"}));
            }
            if (self.locked)() || self.fingerprint(&self.check(&p)?) != print {
                return Err(l("ui.bbee4acf082d"));
            }
            self.used.lock().unwrap().insert(intent.clone());
            let req = adapter_place(&p, &order, &before);
            let mut detail = json!({"provider": p, "demo": demo, "intent": intent});
            for (k, v) in order.as_object().unwrap() {
                detail[k] = v.clone();
            }
            (self.audit)("BROKER_ORDER_REQUESTED", detail);
            match self.send(&p, &req, "order").await {
                Ok(data) => {
                    let result = adapter_placed(&p, &data);
                    (self.audit)("BROKER_ORDER_SENT", json!({"provider": p, "demo": demo, "intent": intent, "orderNo": result["orderNo"]}));
                    let mut out = json!({"status": if demo { "DEMO_SENT" } else { "SENT" }, "provider": p});
                    for (k, v) in result.as_object().unwrap() {
                        out[k] = v.clone();
                    }
                    out["message"] = json!(adapter_message(&p, &data));
                    Ok(out)
                }
                Err(e) if e.rejected => {
                    (self.audit)("BROKER_ORDER_REJECTED", json!({"provider": p, "intent": intent, "error": e.message}));
                    Err(e.message)
                }
                Err(e) => {
                    (self.audit)("BROKER_ORDER_RESULT_UNCERTAIN", json!({"provider": p, "intent": intent, "error": e.message}));
                    Err(format!("{}{}", e.message, l("ui.424d08f52f51")))
                }
            }
        }
        .await;
        self.busy.lock().unwrap().remove(&p);
        r
    }
    /// The JS `cancel` body behind `throw ordersOff()`. Unreachable from the app; contract tests only.
    pub async fn cancel_unreachable(&self, input: &Value) -> R<Value> {
        let p = s(input.get("provider"));
        let before = self.check(&p)?;
        let m = self.mode(&p);
        let (name, _, _) = order_provider(&p).unwrap();
        let demo = m["demo"].as_bool().unwrap_or(false);
        if (self.locked)() {
            return Err(l("ui.e42ef4bafaf6"));
        }
        if !demo && !m["live"].as_bool().unwrap_or(false) {
            return Err(format!("{name}{}", l("ui.9c8ef6be1778")));
        }
        if self.busy.lock().unwrap().contains(&p) {
            return Err(l("ui.b942413ece6a"));
        }
        self.busy.lock().unwrap().insert(p.clone());
        let r = async {
            let want = text(input.get("orderNo"));
            let target = self.list_open(&p, &before).await?.into_iter().find(|o| o["orderNo"] == json!(want));
            let Some(target) = target else { return Err(l("ui.57befd1f265f")) };
            let print = self.fingerprint(&before);
            let mut ask = json!({"action": "CANCEL", "provider": p, "broker": name, "account": self.account(&p)?["label"], "demo": demo});
            for (k, v) in target.as_object().unwrap() {
                ask[k] = v.clone();
            }
            if !(self.confirm)(ask).await {
                return Ok(json!({"status": "CANCELLED"}));
            }
            if (self.locked)() || self.fingerprint(&self.check(&p)?) != print {
                return Err(l("ui.17085c362be8"));
            }
            match self.send(&p, &adapter_cancel(&p, &target, &before), "order").await {
                Ok(data) => {
                    (self.audit)("BROKER_CANCEL_SENT", json!({"provider": p, "orderNo": target["orderNo"]}));
                    Ok(json!({"status": "SENT", "provider": p, "message": adapter_message(&p, &data)}))
                }
                Err(e) if e.rejected => Err(e.message),
                Err(e) => {
                    (self.audit)("BROKER_CANCEL_UNCERTAIN", json!({"provider": p, "orderNo": target["orderNo"], "error": e.message}));
                    Err(format!("{}{}", e.message, l("ui.d96771be1ae0")))
                }
            }
        }
        .await;
        self.busy.lock().unwrap().remove(&p);
        r
    }
}

/// `ordersOff()`: the plain error box (not awaited) and Error("error")
pub fn orders_off(ctx: &crate::ipc::Ctx) -> String {
    if ctx.app.is_some() {
        let c = crate::ipc::Ctx { app: ctx.app.clone(), root: ctx.root.clone(), user_data: ctx.user_data.clone(), version: ctx.version.clone() };
        tokio::spawn(async move {
            let _ = super::toss_backend::show_message_box(&c, None, "error", vec!["OK".into()], 0, Some("Error".into()), "error".into(), None).await;
        });
    }
    "error".into()
}

/// The confirmation dialog texts of `confirmOrder(o)` -> (type, buttons, title, message, detail). The app's confirm
/// shows them with `toss_backend::show_message_box` (default / cancel = the second button).
pub fn confirm_texts(o: &Value) -> (String, Vec<String>, String, String, String) {
    let demo = truthy(o.get("demo"));
    let cancel = o.get("action") == Some(&json!("CANCEL"));
    let action = if cancel { l("ui.9019a1d4df58") } else if o.get("side") == Some(&json!("BUY")) { l("ui.31e4d31e38e4") } else { l("ui.62a65c169fe6") };
    let env = if demo { l("ui.b97275d1834e") } else { l("ui.19aa635d8d8d") };
    let what = if cancel {
        let nm = if truthy(o.get("name")) { format!(" {}", s(o.get("name"))) } else { String::new() };
        let rem = match o.get("remaining") {
            None | Some(Value::Null) => "?".to_string(),
            x => s(x),
        };
        format!("{}{} · {}{nm}{}{rem}{}", l("ui.f9059b1f2dc6"), s(o.get("orderNo")), s(o.get("symbol")), l("ui.6640b47859b1"), l("ui.b86caab4f1e6"))
    } else {
        let pr = if o.get("orderType") == Some(&json!("MARKET")) { l("ui.528e860b9fe1") } else { format!("{}{}{}", l("ui.0b3237219806"), bc::ko(n(o.get("price"))), l("ui.21ba070b23b6")) };
        format!("{} · {}{}{pr}{}{}{}", s(o.get("symbol")), bc::ko(n(o.get("quantity"))), l("ui.cf9e5faf8347"), l("ui.28443778fc46"), bc::ko(n(o.get("amount"))), l("ui.c8bab9958594"))
    };
    let b0 = if demo { format!("{}{action}{}", l("ui.ddf2039d1fd5"), l("ui.508fb484c36c")) } else { format!("{}{action}{}", l("ui.49bdb82cea87"), l("ui.508fb484c36c")) };
    let broker = s(o.get("broker"));
    let title = format!("{env} {action}{}{broker}", l("ui.47ea994693e2"));
    let message = format!("{broker} {env} {action}");
    let detail = format!("{}\n\n{what}{}", s(o.get("account")), if demo { String::new() } else { l("ui.7b8f92e930a9") });
    (if demo { "question" } else { "warning" }.into(), vec![b0, l("ui.1a7f31cadb8c")], title, message, detail)
}
