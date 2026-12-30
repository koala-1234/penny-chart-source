//! 4.0.14 (user): paper trading (모의투자) for the order tab and the AI order tools. Nothing here reaches a broker: it is a
//! ledger in userData/paper-account.json with two cash buckets (USD $10,000 and KRW 10,000,000 to start, editable, reset).
//!
//! - Fills: a MARKET order fills at the quote it comes with (the order tab sends the chart's last price; the AI path asks
//!   Toss and falls back to the last price this ledger saw). LIMIT and the bracket's STOP legs wait for `paper:tick`, the
//!   prices the order tab pushes every 2 s while the app runs (chart last price, else Toss quotes). A resting limit fills
//!   at its own price; a limit that is already marketable when placed fills at the quote; a stop fills at the tick price.
//!   Nothing fills while the app is closed.
//! - Bracket: an entry with stop / target gets two exit legs when it fills (one cancels the other). A leg never closes more
//!   than the position holds; when a position goes flat its remaining legs are cancelled.
//! - Short selling is allowed. Cash rises by the short sale; a short holds collateral of 100% of its market value, so the
//!   free cash is `cash - 2 x short value` (long buys need `free >= cost + fee`).
//! - Costs follow Toss's published schedule (corp.tossinvest.com 수수료 및 증거금, checked 2026-12-16): Korea 0.015% each
//!   side (won below 1 cut) plus 0.20% sell tax (KOSPI 0.05% + 농특세 0.15%, KOSDAQ 0.20%); US 0.1% each side (cents below
//!   0.01 cut, none when the order is $10 or less) plus the SEC fee on sells, max(0.00206%, $0.01) rounded to the cent.
//!   A short sale pays the sell costs, its cover the buy costs.
//! - Realized P&L of a fill = (price - average) x closed quantity (sign of the position) - its fee and tax, so equity - start
//!   = realized + unrealized at any time.
use super::desk_services::validate_order;
use super::main_locale::{l, t};
use super::market_common::{arg, now_ms};
use crate::ipc::{Ctx, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

pub const ACCOUNT: &str = "PAPER";
const FILE: &str = "paper-account.json";
const START_USD: f64 = 10_000.0;
const START_KRW: f64 = 10_000_000.0;
const KEEP_CLOSED: usize = 300;
const KEEP_FILLS: usize = 1000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Money {
    #[serde(rename = "USD", default)]
    pub usd: f64,
    #[serde(rename = "KRW", default)]
    pub krw: f64,
}
impl Money {
    fn get(&self, cur: &str) -> f64 {
        if cur == "KRW" {
            self.krw
        } else {
            self.usd
        }
    }
    fn add(&mut self, cur: &str, v: f64) {
        if cur == "KRW" {
            self.krw = round_cur(cur, self.krw + v);
        } else {
            self.usd = round_cur(cur, self.usd + v);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Position {
    /// signed: > 0 long, < 0 short
    pub qty: f64,
    pub avg: f64,
    pub currency: String,
    pub opened_at: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub id: String,
    pub symbol: String,
    pub currency: String,
    pub side: String,
    /// MARKET | LIMIT | STOP
    pub kind: String,
    pub qty: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    /// OPEN | FILLED | CANCELLED | REJECTED
    pub status: String,
    pub created_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_price: Option<f64>,
    /// USER | AI
    pub source: String,
    /// entry | stop | target
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oco: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fill {
    pub id: String,
    pub order_id: String,
    pub symbol: String,
    pub currency: String,
    pub side: String,
    pub qty: f64,
    pub price: f64,
    pub fee: f64,
    pub tax: f64,
    pub realized: f64,
    pub at: f64,
    pub source: String,
    pub role: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quote {
    pub price: f64,
    pub at: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub v: u32,
    pub rev: u64,
    pub seq: u64,
    pub start: Money,
    pub cash: Money,
    pub realized: Money,
    pub costs: Money,
    pub positions: BTreeMap<String, Position>,
    pub orders: Vec<Order>,
    pub fills: Vec<Fill>,
    pub prices: BTreeMap<String, Quote>,
    pub ai_allowed: bool,
    pub reset_at: f64,
}

impl Account {
    pub fn new(usd: f64, krw: f64, ai_allowed: bool, now: f64) -> Account {
        let start = Money { usd, krw };
        Account {
            v: 1,
            rev: 1,
            seq: 0,
            cash: start.clone(),
            start,
            realized: Money::default(),
            costs: Money::default(),
            positions: BTreeMap::new(),
            orders: vec![],
            fills: vec![],
            prices: BTreeMap::new(),
            ai_allowed,
            reset_at: now,
        }
    }
}

// ---------------------------------------------------------------------------------------------------- arithmetic

fn kr(symbol: &str) -> bool {
    let b = symbol.as_bytes();
    b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}
pub fn currency_of(symbol: &str) -> &'static str {
    if kr(symbol) {
        "KRW"
    } else {
        "USD"
    }
}
fn floor_to(v: f64, places: i32) -> f64 {
    let m = 10f64.powi(places);
    ((v * m) + 1e-7).floor() / m
}
fn round_to(v: f64, places: i32) -> f64 {
    let m = 10f64.powi(places);
    (v * m).round() / m
}
fn round_cur(cur: &str, v: f64) -> f64 {
    round_to(v, if cur == "KRW" { 0 } else { 2 })
}
/// (commission, tax) of one fill, Toss schedule (see the module notes)
pub fn costs(cur: &str, side: &str, notional: f64) -> (f64, f64) {
    let sell = side == "SELL";
    if cur == "KRW" {
        let fee = floor_to(notional * 0.00015, 0);
        let tax = if sell { floor_to(notional * 0.002, 0) } else { 0.0 };
        (fee, tax)
    } else {
        let fee = if notional <= 10.0 { 0.0 } else { floor_to(notional * 0.001, 2) };
        let tax = if sell { round_to(notional * 0.0000206, 2).max(0.01) } else { 0.0 };
        (fee, tax)
    }
}

fn last_price(a: &Account, symbol: &str) -> Option<f64> {
    a.prices.get(symbol).map(|q| q.price).filter(|p| *p > 0.0)
}
/// cash minus the collateral of the shorts (100% of their market value) on top of the short proceeds already in cash
pub fn free_cash(a: &Account, cur: &str) -> f64 {
    let shorts: f64 = a.positions.iter().filter(|(_, p)| p.currency == cur && p.qty < 0.0).map(|(s, p)| -p.qty * last_price(a, s).unwrap_or(p.avg)).sum();
    a.cash.get(cur) - 2.0 * shorts
}

/// Moves cash and the position for one fill; returns the fill (not yet stored).
fn execute(a: &mut Account, o: &Order, qty: f64, price: f64, now: f64) -> Fill {
    let cur = o.currency.as_str();
    let notional = qty * price;
    let (fee, tax) = costs(cur, &o.side, notional);
    let signed = if o.side == "BUY" { qty } else { -qty };
    if o.side == "BUY" {
        a.cash.add(cur, -(notional + fee));
    } else {
        a.cash.add(cur, notional - fee - tax);
    }
    let mut gross = 0.0;
    let pos = a.positions.get(&o.symbol).cloned();
    let next = match pos {
        None => Some(Position { qty: signed, avg: price, currency: cur.into(), opened_at: now }),
        Some(p) if p.qty == 0.0 || (p.qty > 0.0) == (signed > 0.0) => {
            let total = p.qty.abs() + qty;
            Some(Position { qty: p.qty + signed, avg: (p.qty.abs() * p.avg + qty * price) / total, ..p })
        }
        Some(p) => {
            let closed = p.qty.abs().min(qty);
            gross = closed * (price - p.avg) * p.qty.signum();
            let left = p.qty + signed;
            if left.abs() < 1e-9 {
                None
            } else if (left > 0.0) == (p.qty > 0.0) {
                Some(Position { qty: left, ..p })
            } else {
                // flipped: the rest opens at this price
                Some(Position { qty: left, avg: price, currency: cur.into(), opened_at: now })
            }
        }
    };
    match next {
        Some(p) => {
            a.positions.insert(o.symbol.clone(), p);
        }
        None => {
            a.positions.remove(&o.symbol);
        }
    }
    let realized = round_cur(cur, gross) - fee - tax;
    a.realized.add(cur, realized);
    a.costs.add(cur, fee + tax);
    a.prices.insert(o.symbol.clone(), Quote { price, at: now });
    a.seq += 1;
    Fill {
        id: format!("F{:06}", a.seq),
        order_id: o.id.clone(),
        symbol: o.symbol.clone(),
        currency: cur.into(),
        side: o.side.clone(),
        qty,
        price,
        fee,
        tax,
        realized: round_cur(cur, realized),
        at: now,
        source: o.source.clone(),
        role: o.role.clone(),
    }
}

/// Quantity of `o` that would open new exposure (the rest closes the opposite position).
fn opening_qty(a: &Account, o: &Order, qty: f64) -> f64 {
    let p = a.positions.get(&o.symbol).map(|p| p.qty).unwrap_or(0.0);
    let closable = if o.side == "BUY" { (-p).max(0.0) } else { p.max(0.0) };
    (qty - closable).max(0.0)
}
/// Exposure-opening fills must leave free cash >= 0 (tried on a copy).
fn affordable(a: &Account, o: &Order, qty: f64, price: f64, now: f64) -> bool {
    if opening_qty(a, o, qty) <= 0.0 {
        return true;
    }
    let mut copy = a.clone();
    execute(&mut copy, o, qty, price, now);
    free_cash(&copy, &o.currency) >= -1e-9
}

fn next_id(a: &mut Account) -> String {
    a.seq += 1;
    format!("P{:06}", a.seq)
}

/// Fills order `idx` (status, legs, OCO, flat clean-up); Err(reason) when it cannot be afforded (then REJECTED).
fn fill_order(a: &mut Account, idx: usize, price: f64, now: f64) -> Result<Fill, String> {
    let mut o = a.orders[idx].clone();
    let mut qty = o.qty;
    if o.role != "entry" {
        // an exit leg never closes more than the position holds
        let p = a.positions.get(&o.symbol).map(|p| p.qty).unwrap_or(0.0);
        let closable = if o.side == "BUY" { (-p).max(0.0) } else { p.max(0.0) };
        qty = qty.min(closable);
        if qty <= 0.0 {
            let o = &mut a.orders[idx];
            o.status = "CANCELLED".into();
            o.done_at = Some(now);
            o.reason = Some(l("paper.reason.flat"));
            return Err(l("paper.reason.flat"));
        }
    }
    if !affordable(a, &o, qty, price, now) {
        let o = &mut a.orders[idx];
        o.status = "REJECTED".into();
        o.done_at = Some(now);
        o.reason = Some(l("paper.err.funds"));
        return Err(l("paper.err.funds"));
    }
    let fill = execute(a, &o, qty, price, now);
    o.status = "FILLED".into();
    o.done_at = Some(now);
    o.fill_price = Some(price);
    o.qty = qty;
    a.orders[idx] = o.clone();
    // one exit leg cancels the other
    if let Some(group) = &o.oco {
        for x in a.orders.iter_mut().filter(|x| x.status == "OPEN" && x.oco.as_deref() == Some(group) && x.id != o.id) {
            x.status = "CANCELLED".into();
            x.done_at = Some(now);
            x.reason = Some(l("paper.reason.oco"));
        }
    }
    // the bracket's legs once the entry is in
    if o.role == "entry" && (o.stop.is_some() || o.target.is_some()) {
        let exit = if o.side == "BUY" { "SELL" } else { "BUY" };
        let group = format!("G{}", &o.id[1..]);
        let mut legs = vec![];
        if let Some(s) = o.stop {
            legs.push(("STOP", "stop", s));
        }
        if let Some(tg) = o.target {
            legs.push(("LIMIT", "target", tg));
        }
        for (kind, role, px) in legs {
            let id = next_id(a);
            a.orders.push(Order {
                id,
                symbol: o.symbol.clone(),
                currency: o.currency.clone(),
                side: exit.into(),
                kind: kind.into(),
                qty,
                price: Some(px),
                status: "OPEN".into(),
                created_at: now,
                done_at: None,
                fill_price: None,
                source: o.source.clone(),
                role: role.into(),
                oco: Some(group.clone()),
                parent: Some(o.id.clone()),
                stop: None,
                target: None,
                reason: None,
            });
        }
    }
    // flat: the remaining exit legs of this symbol have nothing left to close
    if !a.positions.contains_key(&o.symbol) {
        for x in a.orders.iter_mut().filter(|x| x.status == "OPEN" && x.symbol == o.symbol && x.role != "entry") {
            x.status = "CANCELLED".into();
            x.done_at = Some(now);
            x.reason = Some(l("paper.reason.flat"));
        }
    }
    a.fills.push(fill.clone());
    Ok(fill)
}

/// A price for `symbol`: fills whatever it reaches. Returns the new fills (and whether anything changed).
pub fn on_price(a: &mut Account, symbol: &str, px: f64, now: f64) -> (Vec<Fill>, bool) {
    a.prices.insert(symbol.into(), Quote { price: px, at: now });
    let mut fills = vec![];
    let mut changed = false;
    // in placing order; a fill may add legs (they wait for the next price) or cancel siblings
    let ids: Vec<String> = a.orders.iter().filter(|o| o.status == "OPEN" && o.symbol == symbol).map(|o| o.id.clone()).collect();
    for id in ids {
        let Some(idx) = a.orders.iter().position(|o| o.id == id && o.status == "OPEN") else { continue };
        let o = &a.orders[idx];
        let Some(level) = o.price else { continue };
        let at = match (o.kind.as_str(), o.side.as_str()) {
            ("LIMIT", "BUY") if px <= level => Some(level),
            ("LIMIT", "SELL") if px >= level => Some(level),
            ("STOP", "SELL") if px <= level => Some(px),
            ("STOP", "BUY") if px >= level => Some(px),
            _ => None,
        };
        if let Some(price) = at {
            changed = true;
            if let Ok(f) = fill_order(a, idx, price, now) {
                fills.push(f);
            }
        }
    }
    (fills, changed)
}

fn trim(a: &mut Account) {
    let closed = a.orders.iter().filter(|o| o.status != "OPEN").count();
    if closed > KEEP_CLOSED {
        let mut drop = closed - KEEP_CLOSED;
        a.orders.retain(|o| {
            if drop > 0 && o.status != "OPEN" {
                drop -= 1;
                false
            } else {
                true
            }
        });
    }
    if a.fills.len() > KEEP_FILLS {
        let n = a.fills.len() - KEEP_FILLS;
        a.fills.drain(0..n);
    }
}

fn opt_price(v: Option<&Value>) -> Result<Option<f64>, String> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(x) => {
            let n = super::desk_services::number_of(Some(x));
            if n.is_finite() && n > 0.0 {
                Ok(Some(n))
            } else {
                Err(l("paper.err.bracket"))
            }
        }
    }
}

/// `place`: input {symbol, side, orderType, quantity, price, stop?, target?}; `quote` = the current price (MARKET needs it).
pub fn place(a: &mut Account, input: &Value, source: &str, quote: Option<f64>, now: f64) -> Result<Value, String> {
    let mut checked = input.clone();
    if let Some(o) = checked.as_object_mut() {
        o.insert("accountSeq".into(), json!(ACCOUNT));
    }
    let body = validate_order(&checked)?;
    let symbol = body["symbol"].as_str().unwrap_or("").to_string();
    let side = body["side"].as_str().unwrap_or("BUY").to_string();
    let kind = body["orderType"].as_str().unwrap_or("LIMIT").to_string();
    let qty: f64 = body["quantity"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let limit: Option<f64> = body.get("price").and_then(|v| v.as_str()).and_then(|s| s.parse().ok());
    let cur = currency_of(&symbol).to_string();
    // no quote with the order: the last price this ledger saw in the past minute
    let quote = quote.filter(|q| q.is_finite() && *q > 0.0).or_else(|| a.prices.get(&symbol).filter(|q| now - q.at <= 60_000.0).map(|q| q.price));
    if let Some(q) = quote {
        a.prices.insert(symbol.clone(), Quote { price: q, at: now });
    }
    let reference = if kind == "MARKET" { quote.ok_or_else(|| l("paper.err.noQuote"))? } else { limit.unwrap_or(0.0) };
    let stop = opt_price(input.get("stop"))?;
    let target = opt_price(input.get("target"))?;
    let buy = side == "BUY";
    if stop.is_some_and(|s| if buy { s >= reference } else { s <= reference }) {
        return Err(t("paper.err.stopSide", &[("side", if buy { l("paper.below") } else { l("paper.above") })]));
    }
    if target.is_some_and(|x| if buy { x <= reference } else { x >= reference }) {
        return Err(t("paper.err.targetSide", &[("side", if buy { l("paper.above") } else { l("paper.below") })]));
    }
    let id = next_id(a);
    let order = Order {
        id: id.clone(),
        symbol: symbol.clone(),
        currency: cur.clone(),
        side: side.clone(),
        kind: kind.clone(),
        qty,
        price: limit,
        status: "OPEN".into(),
        created_at: now,
        done_at: None,
        fill_price: None,
        source: source.into(),
        role: "entry".into(),
        oco: None,
        parent: None,
        stop,
        target,
        reason: None,
    };
    if !affordable(a, &order, qty, reference, now) {
        return Err(t("paper.err.fundsDetail", &[("cash", format!("{:.*}", if cur == "KRW" { 0 } else { 2 }, free_cash(a, &cur).max(0.0))), ("currency", cur.clone())]));
    }
    a.orders.push(order);
    let idx = a.orders.len() - 1;
    let marketable = match (kind.as_str(), quote, limit) {
        ("MARKET", Some(q), _) => Some(q),
        ("LIMIT", Some(q), Some(lim)) if (buy && q <= lim) || (!buy && q >= lim) => Some(q),
        _ => None,
    };
    let mut fills = vec![];
    if let Some(px) = marketable {
        match fill_order(a, idx, px, now) {
            Ok(f) => fills.push(f),
            Err(e) => {
                a.orders.pop();
                return Err(e);
            }
        }
    }
    trim(a);
    a.rev += 1;
    let order = a.orders.iter().find(|o| o.id == id).cloned();
    Ok(json!({
        "status": if fills.is_empty() { "OPEN" } else { "FILLED" },
        "order": order,
        "fills": fills,
    }))
}

pub fn cancel(a: &mut Account, id: &str, now: f64) -> Result<Value, String> {
    let Some(o) = a.orders.iter_mut().find(|o| o.id == id) else { return Err(l("paper.err.noOrder")) };
    if o.status != "OPEN" {
        return Err(l("paper.err.notOpen"));
    }
    o.status = "CANCELLED".into();
    o.done_at = Some(now);
    o.reason = Some(l("paper.reason.user"));
    let o = o.clone();
    a.rev += 1;
    Ok(json!({"status": "CANCELLED", "order": o}))
}

/// The ledger plus what the order tab shows: per currency cash / free / value / equity / P&L, positions at the last price.
pub fn view(a: &Account) -> Value {
    let mut sums = serde_json::Map::new();
    for cur in ["USD", "KRW"] {
        let mut value = 0.0;
        let mut unrealized = 0.0;
        for (s, p) in a.positions.iter().filter(|(_, p)| p.currency == cur) {
            let px = last_price(a, s).unwrap_or(p.avg);
            value += p.qty * px;
            unrealized += p.qty * (px - p.avg);
        }
        let equity = a.cash.get(cur) + value;
        let start = a.start.get(cur);
        sums.insert(
            cur.into(),
            json!({
                "start": start, "cash": a.cash.get(cur), "free": round_cur(cur, free_cash(a, cur)), "value": round_cur(cur, value),
                "equity": round_cur(cur, equity), "unrealized": round_cur(cur, unrealized), "realized": a.realized.get(cur),
                "costs": a.costs.get(cur), "returnPct": if start > 0.0 { (equity / start - 1.0) * 100.0 } else { 0.0 },
            }),
        );
    }
    let positions: Vec<Value> = a
        .positions
        .iter()
        .map(|(s, p)| {
            let px = last_price(a, s);
            let last = px.unwrap_or(p.avg);
            json!({
                "symbol": s, "qty": p.qty, "avg": p.avg, "currency": p.currency, "last": px, "openedAt": p.opened_at,
                "unrealized": round_cur(&p.currency, p.qty * (last - p.avg)),
                "pct": if p.avg > 0.0 { (last / p.avg - 1.0) * 100.0 * p.qty.signum() } else { 0.0 },
            })
        })
        .collect();
    json!({
        "account": ACCOUNT, "rev": a.rev, "aiAllowed": a.ai_allowed, "resetAt": a.reset_at,
        "summary": sums, "positions": positions,
        "orders": a.orders, "fills": a.fills,
    })
}

// ---------------------------------------------------------------------------------------------------- the stored ledger

static STATE: Mutex<Option<Account>> = Mutex::new(None);
static CTX: OnceLock<Arc<Ctx>> = OnceLock::new();

fn file() -> std::path::PathBuf {
    CTX.get().map(|c| c.user_data.clone()).unwrap_or_else(crate::ipc::user_data_dir).join(FILE)
}
fn load() -> Account {
    std::fs::read_to_string(file()).ok().and_then(|s| serde_json::from_str::<Account>(&s).ok()).unwrap_or_else(|| Account::new(START_USD, START_KRW, true, now_ms()))
}
fn save(a: &Account) {
    if let Ok(text) = serde_json::to_string(a) {
        let _ = super::hub_common::write_atomic(&file(), &text, false);
    }
}
/// Runs `f` on the ledger; saves and tells the windows when the revision moved.
pub fn with<R>(f: impl FnOnce(&mut Account) -> R) -> R {
    let mut g = STATE.lock().unwrap();
    let a = g.get_or_insert_with(load);
    let before = a.rev;
    let r = f(a);
    if a.rev != before {
        save(a);
        if let Some(ctx) = CTX.get() {
            ctx.emit_all("paper:changed", vec![json!({"rev": a.rev})]);
        }
    }
    r
}

pub fn ai_allowed() -> bool {
    with(|a| a.ai_allowed)
}
pub fn last_known(symbol: &str, max_age_ms: f64) -> Option<f64> {
    let now = now_ms();
    with(|a| a.prices.get(symbol).filter(|q| now - q.at <= max_age_ms).map(|q| q.price))
}
pub fn place_now(input: &Value, source: &str, quote: Option<f64>) -> Result<Value, String> {
    with(|a| place(a, input, source, quote, now_ms()))
}
pub fn cancel_now(id: &str) -> Result<Value, String> {
    with(|a| cancel(a, id, now_ms()))
}
/// AI `get_orders`: OPEN or CLOSED orders of the paper account, newest first.
pub fn orders_now(status: &str) -> Value {
    with(|a| {
        let list: Vec<&Order> = a.orders.iter().rev().filter(|o| (o.status == "OPEN") == (status == "OPEN")).take(100).collect();
        json!({"orders": list})
    })
}
pub fn account_row() -> Value {
    json!({"accountSeq": ACCOUNT, "accountNo": ACCOUNT, "accountType": "PAPER", "name": l("paper.accountName")})
}

fn ok(v: Value) -> Value {
    json!({"ok": true, "data": v})
}
fn fail(e: String) -> Value {
    json!({"ok": false, "error": {"message": e}})
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let _ = CTX.set(ctx.clone());
    r.handle("paper:state", |_c| async move { Ok(ok(with(|a| view(a)))) });
    r.handle("paper:place", |c| async move {
        let p = arg(&c, 0);
        let quote = p.get("quote").map(|v| super::desk_services::number_of(Some(v)));
        Ok(match place_now(&p, "USER", quote) {
            Ok(v) => ok(v),
            Err(e) => fail(e),
        })
    });
    r.handle("paper:cancel", |c| async move {
        let p = arg(&c, 0);
        Ok(match cancel_now(p.get("orderId").and_then(Value::as_str).unwrap_or("")) {
            Ok(v) => ok(v),
            Err(e) => fail(e),
        })
    });
    // {quotes: [{symbol, price}]} -> {rev, fills}
    r.handle("paper:tick", |c| async move {
        let p = arg(&c, 0);
        let quotes = p.get("quotes").and_then(Value::as_array).cloned().unwrap_or_default();
        let now = now_ms();
        Ok(ok(with(|a| {
            let mut fills = vec![];
            let mut changed = false;
            for q in quotes.iter().take(200) {
                let sym = q.get("symbol").and_then(Value::as_str).unwrap_or("").trim().to_uppercase();
                let px = super::desk_services::number_of(q.get("price"));
                if sym.is_empty() || sym.len() > 20 || !(px.is_finite() && px > 0.0) {
                    continue;
                }
                let (f, ch) = on_price(a, &sym, px, now);
                fills.extend(f);
                changed |= ch;
            }
            if changed {
                trim(a);
                a.rev += 1;
            }
            json!({"rev": a.rev, "fills": fills})
        })))
    });
    // {usd, krw}: a fresh account with these balances (AI switch kept)
    r.handle("paper:reset", |c| async move {
        let p = arg(&c, 0);
        let usd = super::desk_services::number_of(p.get("usd"));
        let krw = super::desk_services::number_of(p.get("krw"));
        if !(100.0..=100_000_000.0).contains(&usd) || !(100_000.0..=100_000_000_000.0).contains(&krw) {
            return Ok(fail(l("paper.err.balance")));
        }
        Ok(ok(with(|a| {
            let rev = a.rev;
            *a = Account::new(round_to(usd, 2), krw.round(), a.ai_allowed, now_ms());
            a.rev = rev + 1;
            view(a)
        })))
    });
    // verify runs only: the AI order tools as agent-bridge answers them, with AI (Toss) trading off, so the paper path is
    // shown to work on its own switch. {name, args} -> the tool's answer
    if super::dev_control::test_mode() {
        r.handle("__test:paper-ai", |c| async move {
            let p = arg(&c, 0);
            let trading = super::ai_trading::Trading::new(
                Arc::new(|| json!({})),
                super::toss_backend::order_service(),
                Arc::new(|symbol: String| Box::pin(async move { super::toss_backend::quotes(&symbol).await })),
            );
            let name = p.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let args = p.get("args").cloned().unwrap_or(json!({}));
            Ok(match trading.tool(&name, &args).await {
                Some(Ok(v)) => ok(super::hub_common::strip_undef(&v)),
                Some(Err(e)) => fail(e.message),
                None => fail("not a trading tool".into()),
            })
        });
    }
    r.handle("paper:settings", |c| async move {
        let p = arg(&c, 0);
        Ok(ok(with(|a| {
            if let Some(b) = p.get("aiAllowed").and_then(Value::as_bool) {
                a.ai_allowed = b;
                a.rev += 1;
            }
            json!({"aiAllowed": a.ai_allowed})
        })))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    fn acct() -> Account {
        Account::new(10_000.0, 10_000_000.0, true, 0.0)
    }
    fn order(sym: &str, side: &str, kind: &str, qty: u32, price: Option<f64>) -> Value {
        let mut v = json!({"symbol": sym, "side": side, "orderType": kind, "quantity": qty});
        if let Some(p) = price {
            v["price"] = json!(p);
        }
        v
    }

    #[test]
    fn costs_follow_toss() {
        assert_eq!(costs("USD", "BUY", 1000.0), (1.0, 0.0));
        assert_eq!(costs("USD", "BUY", 10.0), (0.0, 0.0));
        assert_eq!(costs("USD", "SELL", 1000.0), (1.0, 0.02));
        assert_eq!(costs("USD", "SELL", 100.0), (0.1, 0.01));
        assert_eq!(costs("KRW", "BUY", 1_000_000.0), (150.0, 0.0));
        assert_eq!(costs("KRW", "SELL", 1_000_000.0), (150.0, 2000.0));
        assert_eq!(costs("KRW", "BUY", 6_660.0), (0.0, 0.0));
    }

    #[test]
    fn market_buy_then_sell_realizes() {
        let mut a = acct();
        let r = place(&mut a, &order("NVDA", "BUY", "MARKET", 10, None), "USER", Some(100.0), 1.0).unwrap();
        assert_eq!(r["status"], "FILLED");
        assert_eq!(a.cash.usd, 10_000.0 - 1000.0 - 1.0);
        place(&mut a, &order("NVDA", "SELL", "MARKET", 10, None), "USER", Some(110.0), 2.0).unwrap();
        assert!(a.positions.is_empty());
        // 100 gross - 1 buy fee - 1.1 sell fee - 0.02 SEC
        assert!((a.realized.usd - (100.0 - 1.0 - 1.1 - 0.02)).abs() < 1e-9, "{}", a.realized.usd);
        assert!((a.cash.usd - (10_000.0 + a.realized.usd)).abs() < 1e-9);
    }

    #[test]
    fn limit_waits_then_fills_at_its_price() {
        let mut a = acct();
        let r = place(&mut a, &order("AAPL", "BUY", "LIMIT", 5, Some(190.0)), "USER", Some(200.0), 1.0).unwrap();
        assert_eq!(r["status"], "OPEN");
        assert!(on_price(&mut a, "AAPL", 195.0, 2.0).0.is_empty());
        let (f, _) = on_price(&mut a, "AAPL", 189.5, 3.0);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].price, 190.0);
        assert_eq!(a.positions["AAPL"].qty, 5.0);
    }

    #[test]
    fn short_and_cover() {
        let mut a = acct();
        place(&mut a, &order("TSLA", "SELL", "MARKET", 10, None), "USER", Some(200.0), 1.0).unwrap();
        assert_eq!(a.positions["TSLA"].qty, -10.0);
        // proceeds in cash, collateral held: free = cash - 2 x 2000
        assert!((free_cash(&a, "USD") - (a.cash.usd - 4000.0)).abs() < 1e-9);
        place(&mut a, &order("TSLA", "BUY", "MARKET", 10, None), "USER", Some(180.0), 2.0).unwrap();
        assert!(a.positions.is_empty());
        assert!(a.realized.usd > 190.0 && a.realized.usd < 200.0, "{}", a.realized.usd);
    }

    #[test]
    fn bracket_legs_and_oco() {
        let mut a = acct();
        let mut o = order("AMD", "BUY", "MARKET", 10, None);
        o["stop"] = json!(90.0);
        o["target"] = json!(120.0);
        place(&mut a, &o, "USER", Some(100.0), 1.0).unwrap();
        assert_eq!(a.orders.iter().filter(|o| o.status == "OPEN").count(), 2);
        let (f, _) = on_price(&mut a, "AMD", 121.0, 2.0);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].role, "target");
        assert!(a.positions.is_empty());
        assert_eq!(a.orders.iter().filter(|o| o.status == "OPEN").count(), 0);
        // short bracket: stop above, target below; the stop fills at the tick price
        let mut s = order("AMD", "SELL", "MARKET", 4, None);
        s["stop"] = json!(130.0);
        s["target"] = json!(100.0);
        place(&mut a, &s, "USER", Some(121.0), 3.0).unwrap();
        let (f, _) = on_price(&mut a, "AMD", 131.0, 4.0);
        assert_eq!((f[0].role.as_str(), f[0].price, f[0].side.as_str()), ("stop", 131.0, "BUY"));
        assert!(a.positions.is_empty());
    }

    #[test]
    fn bracket_on_wrong_side_is_refused() {
        let mut a = acct();
        let mut o = order("AMD", "BUY", "LIMIT", 1, Some(100.0));
        o["stop"] = json!(105.0);
        assert!(place(&mut a, &o, "USER", None, 1.0).is_err());
    }

    #[test]
    fn not_enough_cash() {
        let mut a = acct();
        assert!(place(&mut a, &order("NVDA", "BUY", "MARKET", 1000, None), "USER", Some(100.0), 1.0).is_err());
        assert!(a.orders.is_empty());
        // no quote and no price seen for this symbol: a market order cannot fill
        assert!(place(&mut a, &order("AMD", "BUY", "MARKET", 1, None), "USER", None, 1.0).is_err());
        // a price seen in the past minute stands in for the missing quote
        assert!(place(&mut a, &order("NVDA", "BUY", "MARKET", 1, None), "USER", None, 30_000.0).is_ok());
        assert!(place(&mut a, &order("NVDA", "BUY", "MARKET", 1, None), "USER", None, 120_000.0).is_err());
    }

    #[test]
    fn korean_sell_tax() {
        let mut a = acct();
        place(&mut a, &order("005930", "BUY", "MARKET", 10, None), "USER", Some(70_000.0), 1.0).unwrap();
        place(&mut a, &order("005930", "SELL", "MARKET", 10, None), "USER", Some(70_000.0), 2.0).unwrap();
        // 700,000 each way: fee 105 + 105, tax 1,400
        assert_eq!(a.realized.krw, -(105.0 + 105.0 + 1400.0));
        assert_eq!(a.cash.krw, 10_000_000.0 - 1610.0);
    }
}
