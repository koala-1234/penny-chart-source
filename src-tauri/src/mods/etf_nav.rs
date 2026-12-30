//! 4.0.12: the last published NAV of an ETF, for the leverage link's premium (괴리율). `market:etf-nav` {symbol}
//! -> {symbol, nav, date: "YYYY-MM-DD", source: "naver", at}. No key; Naver Finance:
//! - US: ac.stock.naver.com finds the Reuters code (NVDL.O, NVDQ.K); api.stock.naver.com/etf/<code>/basic has `navDate` and
//!   `nav` (the issuer's NAV of that day);
//! - KR: m.stock.naver.com/api/stock/<code>/integration, `etfKeyIndicator.nav` with its `deviationRate`. The day is the
//!   `dealTrendInfos` row whose close gives that premium; no matching row means no answer (the intraday `nav` of
//!   `totalInfos` is Naver's running figure and is not used).
//! Kept in memory for an hour; a failure is not retried for 10 minutes. Nothing is invented: no NAV, no answer.
use super::market_common::{arg, field, now_ms, str_or_empty};
use crate::ipc::{Ctx, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

const FRESH_FOR: f64 = 60.0 * 60_000.0;
const MISS_FOR: f64 = 10.0 * 60_000.0;
const UA: &str = "Mozilla/5.0";

#[derive(Default)]
struct Svc {
    memory: Mutex<HashMap<String, Value>>,
    misses: Mutex<HashMap<String, f64>>,
    reuters: Mutex<HashMap<String, String>>,
}
static SVC: OnceLock<Arc<Svc>> = OnceLock::new();

fn kr(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}
fn us(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=6).contains(&b.len()) && b.iter().all(|c| c.is_ascii_uppercase())
}

async fn get_json(url: &str) -> Result<Value, String> {
    let req = penny_core::http::Request::get(url).header("User-Agent", UA).header("Accept", "application/json").timeout(15000);
    let r = penny_core::http::send(req).await.map_err(|e| e.to_string())?;
    if !r.ok() {
        return Err(format!("HTTP {}", r.status));
    }
    r.json().map_err(|e| e.to_string())
}

/// "4,628.88" / "8.44" -> number; "N/A", "-", "" -> None.
fn number(v: &Value) -> Option<f64> {
    let s = match v {
        Value::Number(n) => return n.as_f64().filter(|x| x.is_finite() && *x > 0.0),
        Value::String(s) => s.replace(',', ""),
        _ => return None,
    };
    s.trim().parse::<f64>().ok().filter(|x| x.is_finite() && *x > 0.0)
}
/// "2026.12.15." or "20261215" -> "2026-12-15".
fn date(s: &str) -> Option<String> {
    let d: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    (d.len() == 8).then(|| format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8]))
}

impl Svc {
    async fn reuters_code(&self, s: &str) -> Result<String, String> {
        if let Some(c) = self.reuters.lock().unwrap().get(s) {
            return Ok(c.clone());
        }
        let r = get_json(&format!("https://ac.stock.naver.com/ac?q={s}&target=stock")).await?;
        let code = r["items"]
            .as_array()
            .and_then(|a| a.iter().find(|i| i["code"].as_str() == Some(s) && i["nationCode"].as_str() == Some("USA")))
            .and_then(|i| i["reutersCode"].as_str())
            .map(String::from)
            .ok_or_else(|| "not listed".to_string())?;
        self.reuters.lock().unwrap().insert(s.to_string(), code.clone());
        Ok(code)
    }
    async fn download(&self, s: &str) -> Result<(f64, String), String> {
        if kr(s) {
            let r = get_json(&format!("https://m.stock.naver.com/api/stock/{s}/integration")).await?;
            let k = &r["etfKeyIndicator"];
            let nav = number(&k["nav"]).ok_or("no nav")?;
            let rate = k["deviationRate"].as_f64().ok_or("no premium")? * if k["deviationSign"].as_str() == Some("-") { -1.0 } else { 1.0 };
            let rows = r["dealTrendInfos"].as_array().ok_or("no days")?;
            let day = rows
                .iter()
                .find(|row| number(&row["closePrice"]).is_some_and(|c| ((c / nav - 1.0) * 100.0 - rate).abs() < 0.006))
                .and_then(|row| row["bizdate"].as_str().and_then(date))
                .ok_or("nav day unknown")?;
            return Ok((nav, day));
        }
        let code = self.reuters_code(s).await?;
        let r = get_json(&format!("https://api.stock.naver.com/etf/{code}/basic")).await?;
        let infos = r["stockItemTotalInfos"].as_array().ok_or("no etf info")?;
        let pick = |k: &str| infos.iter().find(|i| i["code"].as_str() == Some(k)).map(|i| i["value"].clone()).unwrap_or(Value::Null);
        let nav = number(&pick("nav")).ok_or("no nav")?;
        let day = pick("navDate").as_str().and_then(date).ok_or("no nav date")?;
        Ok((nav, day))
    }
    async fn get(&self, symbol: &str) -> Result<Value, String> {
        let s = symbol.trim().to_uppercase();
        if !kr(&s) && !us(&s) {
            return Err("unsupported".into());
        }
        let now = now_ms();
        if let Some(h) = self.memory.lock().unwrap().get(&s) {
            if now - h["at"].as_f64().unwrap_or(0.0) < FRESH_FOR {
                return Ok(h.clone());
            }
        }
        if self.misses.lock().unwrap().get(&s).is_some_and(|at| now - at < MISS_FOR) {
            return Err("no nav".into());
        }
        match self.download(&s).await {
            Ok((nav, day)) => {
                let v = json!({"symbol": s, "nav": nav, "date": day, "source": "naver", "at": now});
                self.memory.lock().unwrap().insert(s, v.clone());
                Ok(v)
            }
            Err(e) => {
                self.misses.lock().unwrap().insert(s, now);
                Err(e)
            }
        }
    }
}

pub fn register(r: &mut Router, _ctx: &Arc<Ctx>) {
    let svc = SVC.get_or_init(|| Arc::new(Svc::default())).clone();
    r.handle("market:etf-nav", move |c| {
        let svc = svc.clone();
        async move {
            let p = arg(&c, 0);
            let symbol = str_or_empty(field(&p, "symbol"));
            Ok(match svc.get(&symbol).await {
                Ok(v) => json!({"ok": true, "data": v}),
                Err(e) => json!({"ok": false, "error": {"message": e}}),
            })
        }
    });
}
