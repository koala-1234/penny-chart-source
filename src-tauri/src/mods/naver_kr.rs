//! 4.0.14 (user): the 기업 tab for Korean stocks without an OpenDART key showed only "—", and the title was the code twice.
//! `naver:kr-stock` reads Naver Finance's public mobile API (no key) for one 6-character KRX code and returns the raw parts
//! the renderer turns into the company card (naver-kr.mjs):
//!   integration  -> stockName, totalInfos (시총, PER, EPS, 외인소진율 ...), industryCode
//!   finance/quarter, finance/annual -> 매출액 / 영업이익 / EPS / ROE / 순이익률 (억원, 원, %)
//!   trend        -> the last 10 days of 외국인 / 기관 / 개인 순매수 and 외국인 보유율
//! `{ok, data: {symbol, integration, quarter, annual, trend, at}}`; kept 10 minutes in memory (`force` skips it).
//! A part that fails is `null`; when the integration part fails the answer is `{ok: false}`.
use super::market_common::{arg, now_ms};
use crate::ipc::{Ctx, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

const UA: &str = "Mozilla/5.0";
const KEEP_MS: f64 = 10.0 * 60.0 * 1000.0;

fn cache() -> &'static Mutex<HashMap<String, Value>> {
    static C: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn get_json(url: String) -> Result<Value, String> {
    let req = penny_core::http::Request::get(&url).header("User-Agent", UA).header("Accept", "application/json").timeout(12000);
    let r = penny_core::http::send(req).await.map_err(|e| e.to_string())?;
    if !r.ok() {
        return Err(format!("HTTP {}", r.status));
    }
    r.json().map_err(|e| e.to_string())
}

/// KRX codes: 6 characters, digits and (for newer listings) capital letters, e.g. 035420, 0088M0.
fn valid_code(s: &str) -> bool {
    s.len() == 6 && s.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase()) && s.bytes().next().is_some_and(|c| c.is_ascii_digit())
}

async fn stock(symbol: String, force: bool) -> Value {
    if !valid_code(&symbol) {
        return json!({"ok": false, "error": {"message": "not a Korean stock code"}});
    }
    if !force {
        if let Some(v) = cache().lock().unwrap().get(&symbol) {
            if now_ms() - v["at"].as_f64().unwrap_or(0.0) < KEEP_MS {
                return json!({"ok": true, "data": v});
            }
        }
    }
    let base = format!("https://m.stock.naver.com/api/stock/{symbol}");
    let (a, b, c, d) = futures_util::future::join4(
        get_json(format!("{base}/integration")),
        get_json(format!("{base}/finance/quarter")),
        get_json(format!("{base}/trend")),
        get_json(format!("{base}/finance/annual")),
    )
    .await;
    let integration = match a {
        Ok(v) if v.get("stockName").is_some() => v,
        Ok(_) => return json!({"ok": false, "error": {"message": "Naver Finance: unknown code"}}),
        Err(e) => return json!({"ok": false, "error": {"message": format!("Naver Finance: {e}")}}),
    };
    let data = json!({
        "symbol": symbol,
        "integration": integration,
        "quarter": b.ok(),
        "annual": d.ok(),
        "trend": c.ok().filter(|v| v.is_array()),
        "at": now_ms(),
    });
    cache().lock().unwrap().insert(symbol, data.clone());
    json!({"ok": true, "data": data})
}

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    r.handle("naver:kr-stock", |c| async move {
        let p = arg(&c, 0);
        let symbol = p.get("symbol").and_then(|v| v.as_str()).unwrap_or("").trim().to_uppercase();
        let symbol = symbol.rsplit(':').next().unwrap_or("").to_string();
        let force = p.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
        Ok(stock(symbol, force).await)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codes() {
        assert!(valid_code("035420"));
        assert!(valid_code("0088M0"));
        assert!(!valid_code("NAVER"));
        assert!(!valid_code("AAPL12"));
        assert!(!valid_code("03542"));
    }
}
