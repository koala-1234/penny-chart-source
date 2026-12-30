//! Port of `ai-trading.cjs` (`createTrading({settings, orders, quotes})`): the AI order tools `get_trading_access`,
//! `get_accounts`, `get_orders`, `place_order`, `cancel_order` that agent-bridge's `runTool` answers.
//!
//! SAFETY rules kept from the JS: every tool first checks `aiTradingEnabled` (the AI settings are read again for every
//! check, also after the quote request); `place` validates the order (`validateOrder`), prices MARKET orders at the last
//! quote x 1.1, refuses orders above `aiMaxKRW` / `aiMaxUSD`, and hands OrderService an `authorize` that repeats all of
//! this before the confirmation and right before sending; `cancel` passes the enabled check as its authorize. The user
//! confirmation (`confirmationRequired: true`) and the 3.3.40 orders-off switch are OrderService's (desk_services.rs).
//! Known differences: none intended. TypeErrors on malformed quote answers use V8's texts.
use super::desk_services::{get, null_read, number_of, validate_order, AuthorizeFn, Fut, OrderService};
use super::hub_common::{truthy, ApiErr};
use super::main_locale::{l, t};
use serde_json::{json, Value};
use std::sync::Arc;

pub type QuotesFn = Arc<dyn Fn(String) -> Fut<Result<Value, ApiErr>> + Send + Sync>;

pub struct Trading {
    /// `settings()`: the AI settings (ai-settings.json state)
    pub settings: Arc<dyn Fn() -> Value + Send + Sync>,
    pub orders: Arc<OrderService>,
    pub quotes: QuotesFn,
}

/// The AI order limit as a number: `Some(n)` only for a positive finite limit.
/// 4.0.16 (review): the JS `Number(x) > limit` let an order through when the limit was missing or not a number
/// (`x > NaN` is false). Saving always stores a positive number (ai_settings), so anything else is a broken settings
/// file: fail closed.
fn limit_of(limit: Option<&Value>) -> Option<f64> {
    let n = match limit {
        Some(Value::Object(_)) | Some(Value::Array(_)) | Some(Value::Null) | None => f64::NAN,
        Some(v) => super::sec_common::js_number(v),
    };
    (n.is_finite() && n > 0.0).then_some(n)
}

/// Why an order of `amount` must be refused under `limit`, or None. An amount that is not a finite number is refused too.
fn over_limit(amount: f64, limit: Option<&Value>) -> Option<&'static str> {
    match limit_of(limit) {
        None => Some("invalid"),
        Some(_) if !amount.is_finite() => Some("invalid"),
        Some(n) if amount > n => Some("over"),
        Some(_) => None,
    }
}

impl Trading {
    pub fn new(settings: Arc<dyn Fn() -> Value + Send + Sync>, orders: Arc<OrderService>, quotes: QuotesFn) -> Arc<Trading> {
        Arc::new(Trading { settings, orders, quotes })
    }
    fn enabled(&self) -> Result<(), ApiErr> {
        if !truthy(get(&(self.settings)(), "aiTradingEnabled")) {
            return Err(ApiErr::new(l("en103.main.aitrade.enable")));
        }
        Ok(())
    }
    async fn authorize(&self, input: &Value) -> Result<(), ApiErr> {
        self.enabled()?;
        let body = validate_order(input).map_err(ApiErr::new)?;
        let symbol = body["symbol"].as_str().unwrap_or("").to_string();
        let currency = if super::desk_services::re(r"^[0-9][0-9A-Z]{5}$").is_match(&symbol) { "KRW" } else { "USD" };
        let mut price = number_of(get(&body, "price"));
        if body["orderType"] == "MARKET" {
            let rows = (self.quotes)(symbol.clone()).await?;
            let list = if rows.is_array() {
                rows.clone()
            } else {
                match get(&rows, "prices").filter(|v| truthy(Some(v))) {
                    Some(p) => p.clone(),
                    None => json!([]),
                }
            };
            let Some(list) = list.as_array() else { return Err(ApiErr::new("(intermediate value)(intermediate value)(intermediate value).find is not a function")) };
            let mut q = None;
            for x in list {
                if x.is_null() || crate::ipc::is_undef(x) {
                    return Err(null_read(if x.is_null() { "null" } else { "undefined" }, "symbol"));
                }
                if get(x, "symbol").and_then(Value::as_str) == Some(symbol.as_str()) {
                    q = Some(x);
                    break;
                }
            }
            price = number_of(q.and_then(|q| get(q, "lastPrice"))) * 1.1;
            if !(price > 0.0 && price.is_finite()) {
                return Err(ApiErr::new(l("en103.main.aitrade.noQuote")));
            }
        }
        self.enabled()?;
        let s = (self.settings)();
        let limit = get(&s, if currency == "KRW" { "aiMaxKRW" } else { "aiMaxUSD" });
        match over_limit(number_of(get(&body, "quantity")) * price, limit) {
            Some("over") => return Err(ApiErr::new(t("en103.main.aitrade.limit", &[("limit", super::desk_services::str_of(limit)), ("currency", currency.to_string())]))),
            Some(_) => return Err(ApiErr::new(t("en103.main.aitrade.limitInvalid", &[("currency", currency.to_string())]))),
            None => {}
        }
        Ok(())
    }

    /// `state()`; 4.0.14: plus the in-app paper account (its own switch, no amount limit, no confirmation)
    pub fn state(&self) -> Value {
        let s = (self.settings)();
        let u = |k: &str| super::desk_services::or_undef(get(&s, k));
        json!({"enabled": u("aiTradingEnabled"), "maxKRW": u("aiMaxKRW"), "maxUSD": u("aiMaxUSD"), "confirmationRequired": true, "broker": "toss",
            "paper": {"enabled": paper::ai_allowed(), "accountSeq": paper::ACCOUNT, "confirmationRequired": false}})
    }
    /// 4.0.14: the paper account comes first when its AI switch is on, also with Toss orders off or not connected.
    pub async fn accounts(&self) -> Result<Value, ApiErr> {
        let with_paper = paper::ai_allowed();
        if let Err(e) = self.enabled() {
            return if with_paper { Ok(json!([paper::account_row()])) } else { Err(e) };
        }
        match self.orders.accounts().await {
            Ok(rows) if with_paper => {
                let mut list = vec![paper::account_row()];
                list.extend(rows.as_array().cloned().unwrap_or_default());
                Ok(Value::Array(list))
            }
            Ok(rows) => Ok(rows),
            Err(_) if with_paper => Ok(json!([paper::account_row()])),
            Err(e) => Err(e),
        }
    }
    /// `list({accountSeq, status})`
    pub async fn list(&self, args: &Value) -> Result<Value, ApiErr> {
        if is_paper(args) {
            paper_on()?;
            let status = get(args, "status").and_then(Value::as_str).unwrap_or("OPEN");
            return Ok(paper::orders_now(status));
        }
        self.enabled()?;
        self.orders.orders(get(args, "accountSeq"), get(args, "status")).await
    }
    /// 4.0.14: a paper order. MARKET fills at Toss's last price, else at the last price the paper ledger saw (10 min).
    async fn paper_place(&self, input: &Value) -> Result<Value, ApiErr> {
        paper_on()?;
        let symbol = super::desk_services::js_trim(&super::desk_services::str_of(get(input, "symbol"))).to_uppercase();
        let market = get(input, "orderType").and_then(Value::as_str) == Some("MARKET");
        let mut quote = None;
        // sample (mock) mode answers made-up prices: never fill a paper order on them
        if market && !super::toss_api::mock_mode() {
            if let Ok(rows) = (self.quotes)(symbol.clone()).await {
                let list = if rows.is_array() { rows.clone() } else { get(&rows, "prices").cloned().unwrap_or(json!([])) };
                quote = list.as_array().and_then(|l| l.iter().find(|x| get(x, "symbol").and_then(Value::as_str) == Some(symbol.as_str()))).map(|q| number_of(get(q, "lastPrice"))).filter(|p| p.is_finite() && *p > 0.0);
            }
        }
        let quote = quote.or_else(|| paper::last_known(&symbol, if market { 10.0 * 60_000.0 } else { 60_000.0 }));
        let mut order = input.clone();
        if let Some(o) = order.as_object_mut() {
            for (from, to) in [("stopPrice", "stop"), ("targetPrice", "target")] {
                if let Some(v) = o.get(from).cloned() {
                    o.insert(to.into(), v);
                }
            }
        }
        paper::place_now(&order, "AI", quote).map_err(ApiErr::new)
    }
    pub async fn place(self: &Arc<Self>, input: &Value) -> Result<Value, ApiErr> {
        if is_paper(input) {
            return self.paper_place(input).await;
        }
        self.authorize(input).await?;
        let (me, inp) = (self.clone(), input.clone());
        let again: AuthorizeFn = Arc::new(move || {
            let (me, inp) = (me.clone(), inp.clone());
            Box::pin(async move { me.authorize(&inp).await })
        });
        self.orders.place(input, Some(again)).await
    }
    pub async fn cancel(self: &Arc<Self>, input: &Value) -> Result<Value, ApiErr> {
        if is_paper(input) {
            paper_on()?;
            return paper::cancel_now(&super::desk_services::str_of(get(input, "orderId"))).map_err(ApiErr::new);
        }
        self.enabled()?;
        let me = self.clone();
        let enabled: AuthorizeFn = Arc::new(move || {
            let r = me.enabled();
            Box::pin(async move { r })
        });
        self.orders.cancel(input, Some(enabled)).await
    }
    /// agent-bridge `tradingTools[name](args||{})`; None = not a trading tool
    pub async fn tool(self: &Arc<Self>, name: &str, args: &Value) -> Option<Result<Value, ApiErr>> {
        Some(match name {
            "get_trading_access" => Ok(self.state()),
            "get_accounts" => self.accounts().await,
            "get_orders" => self.list(args).await,
            "place_order" => self.place(args).await,
            "cancel_order" => self.cancel(args).await,
            _ => return None,
        })
    }
}

use super::paper_trading as paper;
fn is_paper(args: &Value) -> bool {
    get(args, "accountSeq").and_then(Value::as_str) == Some(paper::ACCOUNT)
}
fn paper_on() -> Result<(), ApiErr> {
    if paper::ai_allowed() {
        Ok(())
    } else {
        Err(ApiErr::new(l("paper.err.aiOff")))
    }
}

pub const TOOLS: [&str; 5] = ["get_trading_access", "get_accounts", "get_orders", "place_order", "cancel_order"];

#[cfg(test)]
mod limit_tests {
    use super::over_limit;
    use serde_json::json;

    #[test]
    fn missing_or_bad_limit_refuses() {
        for v in [json!(null), json!("abc"), json!({}), json!([]), json!(0), json!(-5), json!("")] {
            assert_eq!(over_limit(10.0, Some(&v)), Some("invalid"), "{v:?}");
        }
        assert_eq!(over_limit(10.0, None), Some("invalid"));
        assert_eq!(over_limit(10.0, Some(&json!("abc"))), Some("invalid"));
        assert_eq!(over_limit(10.0, Some(&json!(0))), Some("invalid"));
    }

    #[test]
    fn number_limits() {
        assert_eq!(over_limit(99.0, Some(&json!(100))), None);
        assert_eq!(over_limit(100.0, Some(&json!(100))), None);
        assert_eq!(over_limit(100.5, Some(&json!(100))), Some("over"));
        assert_eq!(over_limit(50.0, Some(&json!("100"))), None);
        assert_eq!(over_limit(f64::NAN, Some(&json!(100))), Some("invalid"));
        assert_eq!(over_limit(f64::INFINITY, Some(&json!(100))), Some("invalid"));
    }
}
