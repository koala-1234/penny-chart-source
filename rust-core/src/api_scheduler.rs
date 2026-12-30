//! Port of the pure parts of api-scheduler.cjs: which Toss rate-limit group a path belongs to, the minimum gap per group,
//! and how long to wait after a 429. The queue itself (timers, the injected `operation()` that returns the Response, the
//! priority sort) stays in the proxy: it only calls back into JS.
#[path = "prefs_jsjson.rs"]
mod js;
#[path = "stage2_util.rs"]
mod util;

/// Minimum spacing (ms) per group; DEFAULT and unknown names use 400.
pub fn group_gap(name: &str) -> f64 {
    match name {
        "AUTH" | "ASSET" | "STOCK" => 300.0,
        "ACCOUNT" | "CONDITIONAL_ORDER_HISTORY" => 1100.0,
        "MARKET_INFO" | "ORDER_INFO" => 400.0,
        "MARKET_DATA" => 220.0,
        "MARKET_DATA_CHART" => 80.0,
        "ORDER" => 150.0,
        "ORDER_HISTORY" => 300.0,
        _ => 400.0,
    }
}

pub fn group_for(api_path: &str) -> &'static str {
    let p = api_path;
    if p == "/oauth2/token" {
        return "AUTH";
    }
    if p == "/api/v1/candles" {
        return "MARKET_DATA_CHART";
    }
    if matches!(p, "/api/v1/prices" | "/api/v1/orderbook" | "/api/v1/trades" | "/api/v1/price-limits") {
        return "MARKET_DATA";
    }
    if p == "/api/v1/accounts" {
        return "ACCOUNT";
    }
    if p == "/api/v1/holdings" {
        return "ASSET";
    }
    if matches!(p, "/api/v1/buying-power" | "/api/v1/commissions" | "/api/v1/sellable-quantity") {
        return "ORDER_INFO";
    }
    if p == "/api/v1/conditional-orders" {
        return "CONDITIONAL_ORDER_HISTORY";
    }
    if p == "/api/v1/orders" {
        return "ORDER_HISTORY";
    }
    if p.starts_with("/api/v1/stocks") {
        return "STOCK";
    }
    // /^\/api\/v1\/(exchange-rate|market-calendar)/ : prefix match only
    if p.starts_with("/api/v1/exchange-rate") || p.starts_with("/api/v1/market-calendar") {
        return "MARKET_INFO";
    }
    "DEFAULT"
}

/// `retry_after` / `reset`: the header texts (None when absent). Same arithmetic and order of checks as the JS.
pub fn retry_delay(retry_after: Option<&str>, reset: Option<&str>, now: f64, attempt: f64) -> f64 {
    if let Some(v) = retry_after.filter(|v| !v.is_empty()) {
        let seconds = js::to_number(Some(&serde_json::Value::String(v.to_string())));
        if seconds.is_finite() {
            return f64::max(250.0, seconds * 1000.0) + 100.0;
        }
        let t = util::parse_date(v);
        if t.is_finite() {
            return f64::max(250.0, t - now) + 100.0;
        }
    }
    let reset = reset.map(|r| js::to_number(Some(&serde_json::Value::String(r.to_string())))).unwrap_or(0.0);
    f64::max(1000.0 * 2f64.powf(attempt), if reset.is_finite() { reset * 1000.0 } else { 0.0 }) + 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn groups() {
        assert_eq!(group_for("/api/v1/candles"), "MARKET_DATA_CHART");
        assert_eq!(group_for("/api/v1/exchange-rates"), "MARKET_INFO");
        assert_eq!(group_for("/x"), "DEFAULT");
        assert_eq!(retry_delay(Some("2"), None, 0.0, 0.0), 2100.0);
        assert_eq!(retry_delay(None, None, 0.0, 2.0), 4100.0);
    }
}
