//! 4.1.0: FRED (Federal Reserve Bank of St. Louis) economic series for the 지표 tab: CPI, PCE, unemployment, payrolls …
//! `fred:status | configure | remove | probe`. The key is the user's own (free), stored encrypted (Windows DPAPI, like the iTick
//! and FMP keys) in userData/fred-settings.json and only sent to api.stlouisfed.org.
//! `series("FRED:<series id>:<units>")` answers market_widgets' request for a daily-published series; the points are kept in
//! userData/fred-cache/ for 6 h and the saved copy is served when a request fails.
//! FRED v1 takes the key as a query parameter, so every error text goes through `mask`.
use super::market_common::{arg, envelope, now_ms, secure, truthy, write_replace};
use crate::ipc::{Ctx, Router};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

const BASE: &str = "https://api.stlouisfed.org/fred/series/observations";
const FRESH: f64 = 6.0 * 3_600_000.0;
const UNITS: [&str; 5] = ["lin", "chg", "pch", "pc1", "pca"];

struct Svc {
    file: PathBuf,
    cache: PathBuf,
    config: Mutex<Map<String, Value>>,
    /// one request at a time: the board asks for many series at once
    gate: tokio::sync::Mutex<()>,
}
static SVC: OnceLock<Arc<Svc>> = OnceLock::new();

fn s(v: Option<&Value>) -> String {
    v.and_then(|x| x.as_str()).unwrap_or("").to_string()
}
fn mask(text: &str, key: &str) -> String {
    if key.is_empty() { text.to_string() } else { text.replace(key, "***") }
}
fn no_key() -> String {
    if super::main_locale::language() == "en" { "FRED key needed (Options › Connections)".into() } else { "FRED 키 필요 (옵션 › 연결)".into() }
}
/// days since 1970-01-01 of a YYYY-MM-DD date
fn day_number(d: &str) -> Option<i64> {
    let mut it = d.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, day) = (it.next()??, it.next()??, it.next()??);
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    Some(era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468)
}
/// FRED observations -> [{date, time, value}], oldest first; "." marks a missing value and is skipped
fn points_of(body: &Value) -> Vec<Value> {
    body.get("observations")
        .and_then(|o| o.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    let date = x.get("date")?.as_str()?;
                    let value: f64 = x.get("value")?.as_str()?.trim().parse().ok().filter(|v: &f64| v.is_finite())?;
                    Some(json!({"date": date, "time": day_number(date)? * 86_400, "value": value}))
                })
                .collect()
        })
        .unwrap_or_default()
}

impl Svc {
    fn load(dir: &std::path::Path) -> Svc {
        let file = dir.join("fred-settings.json");
        let config = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        Svc { file, cache: dir.join("fred-cache"), config: Mutex::new(config), gate: tokio::sync::Mutex::new(()) }
    }
    fn save(&self, m: Map<String, Value>) -> Result<(), String> {
        write_replace(&self.file, Value::Object(m.clone()).to_string().as_bytes())?;
        *self.config.lock().unwrap() = m;
        Ok(())
    }
    fn key(&self) -> String {
        match self.config.lock().unwrap().get("apiKeyEncrypted") {
            Some(v) if truthy(v) => secure::decrypt(&s(Some(v))),
            _ => String::new(),
        }
    }
    fn status(&self) -> Value {
        let c = self.config.lock().unwrap().clone();
        json!({"configured": !self.key().is_empty(), "lastSuccess": c.get("lastSuccess"), "lastError": c.get("lastError"), "source": "FRED"})
    }
    fn configure(&self, p: &Value) -> Result<Value, String> {
        let value = s(p.get("apiKey")).trim().to_lowercase();
        if value.len() != 32 || !value.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) {
            return Err(if super::main_locale::language() == "en" { "A FRED key has 32 letters and digits.".into() } else { "FRED 키는 영문·숫자 32자입니다.".into() });
        }
        if !secure::available() {
            return Err("secure storage is not available".into());
        }
        let mut m = Map::new();
        m.insert("apiKeyEncrypted".into(), Value::String(secure::encrypt(&value)?));
        self.save(m)?;
        Ok(self.status())
    }
    fn remove(&self) -> Result<Value, String> {
        self.save(Map::new())?;
        Ok(self.status())
    }
    async fn request(&self, id: &str, units: &str, key: &str, start: &str) -> Result<Vec<Value>, String> {
        let url = format!("{BASE}?series_id={id}&units={units}&observation_start={start}&file_type=json&api_key={key}");
        let outcome: Result<Vec<Value>, String> = async {
            let r = penny_core::http::send(penny_core::http::Request::get(&url).header("accept", "application/json").timeout(20000)).await.map_err(|e| e.to_string())?;
            let body: Value = r.json().unwrap_or(Value::Null);
            if !r.ok() {
                return Err(format!("FRED HTTP {} {}", r.status, s(body.get("error_message"))).trim().to_string());
            }
            let points = points_of(&body);
            if points.is_empty() { Err(format!("FRED {id}: no data")) } else { Ok(points) }
        }
        .await
        .map_err(|e| mask(&e, key));
        // only write the settings file when the outcome changed (or once an hour)
        let mut m = self.config.lock().unwrap().clone();
        let changed = match &outcome {
            Ok(_) => {
                let last = m.get("lastSuccess").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let had = m.remove("lastError").is_some();
                m.insert("lastSuccess".into(), json!(now_ms()));
                had || now_ms() as f64 - last > 3_600_000.0
            }
            Err(e) => m.insert("lastError".into(), Value::String(e.clone())) != Some(Value::String(e.clone())),
        };
        // the key may have been removed while the request ran: never bring it back
        if changed && !self.key().is_empty() {
            let _ = self.save(m);
        }
        outcome
    }
    async fn probe(&self) -> Result<Value, String> {
        let key = self.key();
        if key.is_empty() {
            return Err(no_key());
        }
        let points = self.request("UNRATE", "lin", &key, "2020-01-01").await?;
        Ok(json!({"last": points.last(), "status": self.status()}))
    }
    async fn series(&self, spec: &str) -> Result<Value, String> {
        let mut it = spec.trim_start_matches("FRED:").split(':');
        let (id, units) = (it.next().unwrap_or(""), it.next().unwrap_or("lin"));
        if id.is_empty() || id.len() > 40 || !id.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) || !UNITS.contains(&units) {
            return Err("FRED: bad series".into());
        }
        let key = self.key();
        if key.is_empty() {
            return Err(no_key());
        }
        let _one = self.gate.lock().await;
        let file = self.cache.join(format!("{id}-{units}.json"));
        let saved: Option<Value> = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok());
        if let Some(v) = &saved {
            if now_ms() as f64 - v.get("fetchedAt").and_then(|x| x.as_f64()).unwrap_or(0.0) < FRESH {
                return Ok(v.clone());
            }
        }
        match self.request(id, units, &key, "1990-01-01").await {
            Ok(points) => {
                let v = json!({"points": points, "source": format!("FRED · {id}"), "fetchedAt": now_ms()});
                let _ = std::fs::create_dir_all(&self.cache);
                let _ = write_replace(&file, v.to_string().as_bytes());
                Ok(v)
            }
            Err(e) => saved.ok_or(e),
        }
    }
}

fn service(ctx: &Ctx) -> Arc<Svc> {
    SVC.get_or_init(|| Arc::new(Svc::load(&ctx.user_data))).clone()
}
/// for market_widgets: {points: [{date, time, value}], source}
pub async fn series(spec: &str) -> Result<Value, String> {
    match SVC.get() {
        Some(svc) => svc.series(spec).await,
        None => Err("FRED is not ready".into()),
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let svc = service(ctx);
    for ch in ["fred:status", "fred:configure", "fred:remove", "fred:probe"] {
        let svc = svc.clone();
        r.handle(ch, move |c| {
            let svc = svc.clone();
            async move {
                let p = arg(&c, 0);
                Ok(envelope(match ch {
                    "fred:status" => Ok(svc.status()),
                    "fred:configure" => svc.configure(&p),
                    "fred:remove" => svc.remove(),
                    _ => svc.probe().await,
                }))
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn observations_to_points() {
        let b = json!({"observations": [{"date": "1970-01-02", "value": "1.5"}, {"date": "2024-02-29", "value": "."}, {"date": "2026-11-01", "value": "4.4"}]});
        let p = points_of(&b);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0]["time"], json!(86_400));
        assert_eq!(p[1]["time"], json!(1_793_491_200i64));
        assert_eq!(day_number("2026-13-01"), None);
        assert_eq!(mask("bad key abc", "abc"), "bad key ***");
    }
}
