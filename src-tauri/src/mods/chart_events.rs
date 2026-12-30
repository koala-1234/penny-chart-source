//! 4.0.9: events drawn along a chart's time axis (dividends, splits, earnings) for stocks and ETFs. `market:chart-events`.
//! - dividends and splits: Yahoo's chart endpoint with `events=div|split` (quarterly bars, so the reply stays small); US and
//!   Korean listings (.KS / .KQ), no key;
//! - earnings: Yahoo's last four reported quarters (date, EPS, consensus, surprise) and the next date (US only, no key),
//!   plus older release dates from SEC 8-K filings with item 2.02 when the user has set the SEC contact (Options > data);
//! - one JSON per symbol in userData/chart-events, fresh for 12 hours; a network error returns the stale copy.
//! Dates are the exchange's own calendar days (`YYYY-MM-DD`); the chart puts a mark on the bar of that day.
use super::market_common::{arg, field, now_ms, read_json, str_or_empty, write_replace};
use crate::ipc::{Ctx, Router};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

const FRESH_FOR: f64 = 12.0 * 3_600_000.0;
const MISS_FOR: f64 = 10.0 * 60_000.0;
const UA: &str = "Mozilla/5.0";

struct Svc {
    dir: PathBuf,
    memory: Mutex<HashMap<String, Value>>,
    misses: Mutex<HashMap<String, f64>>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}
static SVC: OnceLock<Arc<Svc>> = OnceLock::new();

fn kr(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 6 && b[0].is_ascii_digit() && b[1..].iter().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}
fn us(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=10).contains(&b.len()) && b[0].is_ascii_uppercase() && b[1..].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-')
}
/// Crypto pairs (KRW-BTC, BTCUSDT) and index names are not stocks: no marks.
fn stock(s: &str) -> bool {
    !s.starts_with("KRW-") && !s.ends_with("USDT") && !["KOSPI", "KOSDAQ"].contains(&s) && (kr(s) || us(s))
}

async fn get_json(url: &str) -> Result<Value, String> {
    let req = penny_core::http::Request::get(url).header("User-Agent", UA).header("Accept", "application/json").timeout(15000);
    let r = penny_core::http::send(req).await.map_err(|e| e.to_string())?;
    if !r.ok() {
        return Err(format!("HTTP {}", r.status));
    }
    r.json().map_err(|e| e.to_string())
}

/// days since 1970-01-01 -> (y, m, d)  (Howard Hinnant's civil_from_days)
fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}
/// (y, m, d) -> days since 1970-01-01
fn days(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}
fn ymd(y: i64, m: u32, d: u32) -> String {
    format!("{y:04}-{m:02}-{d:02}")
}
/// "YYYY-MM-DD" -> days since 1970-01-01
fn day_number(s: &str) -> Option<i64> {
    let p: Vec<&str> = s.split('-').collect();
    (p.len() == 3).then_some(())?;
    Some(days(p[0].parse().ok()?, p[1].parse().ok()?, p[2].parse().ok()?))
}
/// unix seconds + the exchange's UTC offset -> the exchange's calendar day
fn day(ts: f64, offset: f64) -> Option<String> {
    if !ts.is_finite() {
        return None;
    }
    let (y, m, d) = civil(((ts + offset) / 86_400.0).floor() as i64);
    Some(ymd(y, m, d))
}
fn num(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Number(n)) => json!(n),
        Some(Value::String(s)) => s.trim().trim_start_matches('$').replace(',', "").parse::<f64>().ok().filter(|x| x.is_finite()).map_or(Value::Null, |x| json!(x)),
        _ => Value::Null,
    }
}

/// Yahoo: dividends and splits of the first candidate that answers.
async fn yahoo(symbol: &str) -> Result<(String, String, String, f64, Vec<Value>), String> {
    let candidates = if kr(symbol) { vec![format!("{symbol}.KS"), format!("{symbol}.KQ")] } else { vec![symbol.replace('.', "-")] };
    let mut last = String::from("no data");
    for name in candidates {
        let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=3mo&range=max&events=div%7Csplit", name);
        let r = match get_json(&url).await {
            Ok(r) => r,
            Err(e) => {
                last = e;
                continue;
            }
        };
        let Some(res) = r.pointer("/chart/result/0") else {
            last = r.pointer("/chart/error/description").and_then(|v| v.as_str()).unwrap_or("no data").to_string();
            continue;
        };
        let offset = res.pointer("/meta/gmtoffset").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let tz = res.pointer("/meta/exchangeTimezoneName").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let currency = res.pointer("/meta/currency").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let mut out = Vec::new();
        if let Some(m) = res.pointer("/events/dividends").and_then(|v| v.as_object()) {
            for d in m.values() {
                if let (Some(ts), Some(amount)) = (d.get("date").and_then(|v| v.as_f64()), d.get("amount").and_then(|v| v.as_f64())) {
                    if let Some(date) = day(ts, offset) {
                        out.push(json!({"type": "div", "date": date, "amount": amount}));
                    }
                }
            }
        }
        if let Some(m) = res.pointer("/events/splits").and_then(|v| v.as_object()) {
            for d in m.values() {
                let (Some(ts), Some(n), Some(k)) = (d.get("date").and_then(|v| v.as_f64()), d.get("numerator").and_then(|v| v.as_f64()), d.get("denominator").and_then(|v| v.as_f64())) else { continue };
                if n > 0.0 && k > 0.0 {
                    if let Some(date) = day(ts, offset) {
                        out.push(json!({"type": "split", "date": date, "ratio": format!("{}:{}", n, k), "factor": n / k}));
                    }
                }
            }
        }
        return Ok((name, tz, currency, offset, out));
    }
    Err(last)
}

/// Yahoo's quote summary: the last four reported quarters and the next date (US listings). 4.0.16: in place of Nasdaq's API, which
/// leaves the app's requests without an answer (two waits of 15 s, and no earnings at all).
async fn earnings(symbol: &str) -> Result<Value, String> {
    let url = format!("https://query2.finance.yahoo.com/v10/finance/quoteSummary/{}?modules=earnings,calendarEvents", symbol.replace('.', "-"));
    match tokio::time::timeout(std::time::Duration::from_secs(10), penny_core::yahoo_auth::get_json(&url)).await {
        Ok(Ok(v)) => Ok(v.pointer("/quoteSummary/result/0").cloned().unwrap_or(Value::Null)),
        Ok(Err(e)) if e.status == Some(404) => Ok(Value::Null), // a fund has no earnings
        Ok(Err(e)) => Err(e.message),
        Err(_) => Err("timeout".into()),
    }
}
/// That answer -> the marks and the next date (`offset`: the exchange's UTC offset)
fn earnings_rows(r: &Value, offset: f64, today: &str) -> (Vec<Value>, Value) {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let raw = |v: &Value, k: &str| v.get(k).and_then(|x| x.get("raw")).and_then(|x| x.as_f64());
    let mut rows = Vec::new();
    for q in r.pointer("/earnings/earningsChart/quarterly").and_then(|v| v.as_array()).into_iter().flatten() {
        let Some(date) = raw(q, "reportedDate").and_then(|t| day(t, offset)) else { continue };
        let quarter = raw(q, "periodEndDate").filter(|t| t.is_finite()).map(|t| civil((t / 86_400.0).floor() as i64)).map_or(String::new(), |(y, m, _)| format!("{} {y}", MONTHS[m as usize - 1]));
        rows.push(json!({"type": "earn", "date": date, "quarter": quarter, "eps": raw(q, "actual"), "estimate": raw(q, "estimate"), "surprise": num(q.get("surprisePct")), "source": "yahoo"}));
    }
    let cal = r.pointer("/calendarEvents/earnings");
    let next = cal
        .and_then(|c| c.pointer("/earningsDate/0/raw"))
        .and_then(|v| v.as_f64())
        .and_then(|t| day(t, offset))
        .filter(|d| d.as_str() >= today && !rows.iter().any(|r| r["date"] == json!(d)))
        .map_or(Value::Null, |d| json!({"date": d, "estimated": cal.and_then(|c| c.get("isEarningsDateEstimate")) == Some(&json!(true)), "estimate": cal.and_then(|c| raw(c, "earningsAverage"))}));
    (rows, next)
}

impl Svc {
    fn file(&self, s: &str) -> PathBuf {
        self.dir.join(format!("events-{}.json", s.replace(['.', '-'], "_")))
    }
    async fn download(&self, ctx: &Ctx, s: &str, now: f64, old: Option<&Value>) -> Result<Value, String> {
        let american = us(s) && !kr(s);
        let (chart, earned) = tokio::join!(yahoo(s), async {
            if american { earnings(s).await } else { Ok(Value::Null) }
        });
        let (yname, tz, currency, offset, mut events) = chart?;
        let mut next = Value::Null;
        let complete = earned.is_ok();
        if american {
            let rows = match earned {
                Ok(r) => {
                    let (rows, n) = earnings_rows(&r, offset, &day(now / 1000.0, offset).unwrap_or_default());
                    next = n;
                    rows
                }
                // no answer this time: the earlier copy's earnings stay
                Err(_) => {
                    next = old.and_then(|o| o.get("next")).cloned().unwrap_or(Value::Null);
                    old.and_then(|o| o.get("events")).and_then(|v| v.as_array()).into_iter().flatten().filter(|e| e["type"] == "earn" && e["source"] != "sec").cloned().collect()
                }
            };
            let known: Vec<String> = rows.iter().filter_map(|r| r.get("date").and_then(|v| v.as_str()).map(String::from)).collect();
            // SEC release dates the Yahoo rows do not have yet (a release filed the day after the call counts as the same one)
            for d in super::sec_data::service(ctx).earnings_dates(s).await {
                let near = known.iter().any(|k| matches!((day_number(k), day_number(&d)), (Some(a), Some(b)) if (a - b).abs() <= 3));
                if !near {
                    events.push(json!({"type": "earn", "date": d, "source": "sec"}));
                }
            }
            events.extend(rows);
        }
        events.sort_by(|a, b| a["date"].as_str().cmp(&b["date"].as_str()));
        Ok(json!({"symbol": s, "yahoo": yname, "timezone": tz, "currency": currency, "events": events, "next": next, "at": now, "earnings": complete}))
    }
    async fn get(&self, ctx: &Ctx, symbol: &str) -> Result<Value, String> {
        let s = symbol.trim().to_uppercase();
        if !stock(&s) {
            return Ok(json!({"symbol": s, "events": [], "next": null, "unsupported": true}));
        }
        let lock = self.locks.lock().unwrap().entry(s.clone()).or_default().clone();
        let _g = lock.lock().await;
        let now = now_ms();
        let mut hit = self.memory.lock().unwrap().get(&s).cloned();
        if hit.is_none() {
            hit = read_json(&self.file(&s)).filter(|v| v.get("events").is_some_and(|e| e.is_array()));
        }
        if let Some(h) = &hit {
            self.memory.lock().unwrap().insert(s.clone(), h.clone());
            // without its earnings (no answer, or a copy saved before 4.0.16) it is asked again soon
            let keep = match h.get("earnings").and_then(|v| v.as_bool()) {
                Some(true) => FRESH_FOR,
                Some(false) => MISS_FOR,
                None => if us(&s) && !kr(&s) { 0.0 } else { FRESH_FOR },
            };
            if now - h.get("at").and_then(|v| v.as_f64()).unwrap_or(0.0) < keep {
                return Ok(h.clone());
            }
        }
        if let Some(at) = self.misses.lock().unwrap().get(&s).copied() {
            if now - at < MISS_FOR {
                return hit.map(|mut h| {
                    h["stale"] = json!(true);
                    h
                }).ok_or_else(|| "no data".to_string());
            }
        }
        match self.download(ctx, &s, now, hit.as_ref()).await {
            Ok(v) => {
                let _ = std::fs::create_dir_all(&self.dir);
                let _ = write_replace(&self.file(&s), v.to_string().as_bytes());
                self.memory.lock().unwrap().insert(s.clone(), v.clone());
                self.misses.lock().unwrap().remove(&s);
                Ok(v)
            }
            Err(e) => {
                self.misses.lock().unwrap().insert(s.clone(), now);
                match hit {
                    Some(mut h) => {
                        h["stale"] = json!(true);
                        Ok(h)
                    }
                    None => Err(e),
                }
            }
        }
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let svc = SVC
        .get_or_init(|| Arc::new(Svc { dir: ctx.user_data.join("chart-events"), memory: Mutex::default(), misses: Mutex::default(), locks: Mutex::default() }))
        .clone();
    let host = ctx.clone();
    r.handle("market:chart-events", move |c| {
        let (svc, host) = (svc.clone(), host.clone());
        async move {
            let p = arg(&c, 0);
            let symbol = str_or_empty(field(&p, "symbol"));
            Ok(match svc.get(&host, &symbol).await {
                Ok(v) => json!({"ok": true, "data": v}),
                Err(e) => json!({"ok": false, "error": {"message": e}}),
            })
        }
    });
}
