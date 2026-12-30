//! 4.0.10: iTick (https://itick.org) API key for futures quotes such as CME NQ (E-mini Nasdaq-100).
//! `itick:status | configure | remove | probe`. The key is the user's own, stored encrypted (Windows DPAPI, like the FMP and
//! Coinalyze keys) in userData/itick-settings.json and only sent to api.itick.org in the `token` header.
//! `probe` asks for one NQ quote (GET /future/quote?region=US&code=NQ; the free plan allows 5 REST calls a minute) and keeps
//! the result (time, price, or the error) so Options can show whether the key works. Nothing else uses the key yet.
use super::market_common::{arg, envelope, now_ms, secure, truthy, write_replace};
use crate::ipc::{Ctx, Router};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

const BASE: &str = "https://api.itick.org";

struct Svc {
    file: PathBuf,
    config: Mutex<Map<String, Value>>,
}
static SVC: OnceLock<Arc<Svc>> = OnceLock::new();

fn s(v: Option<&Value>) -> String {
    v.and_then(|x| x.as_str()).unwrap_or("").to_string()
}

impl Svc {
    fn load(file: PathBuf) -> Svc {
        let config = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        Svc { file, config: Mutex::new(config) }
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
        json!({"configured": !self.key().is_empty(), "lastSuccess": c.get("lastSuccess"), "lastError": c.get("lastError"),
            "lastQuote": c.get("lastQuote"), "source": "iTick", "base": BASE})
    }
    fn configure(&self, p: &Value) -> Result<Value, String> {
        let value = s(p.get("apiKey")).trim().to_string();
        if value.is_empty() {
            return Err("empty key".into());
        }
        if !(8..=256).contains(&value.len()) || !value.chars().all(|c| c.is_ascii_graphic()) {
            return Err("key format: 8-256 letters, digits or symbols without spaces".into());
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
    /// one NQ quote with the saved key; the outcome is kept for the status line
    async fn probe(&self) -> Result<Value, String> {
        let key = self.key();
        if key.is_empty() {
            return Err("no key".into());
        }
        let req = penny_core::http::Request::get(&format!("{BASE}/future/quote?region=US&code=NQ")).header("token", &key).header("accept", "application/json").timeout(15000);
        let outcome: Result<Value, String> = async {
            let r = penny_core::http::send(req).await.map_err(|e| e.to_string())?;
            let body: Value = r.json().unwrap_or(Value::Null);
            if !r.ok() {
                let msg = s(body.get("msg"));
                return Err(format!("HTTP {}{}", r.status, if msg.is_empty() { String::new() } else { format!(" · {msg}") }));
            }
            let code = body.get("code").and_then(|c| c.as_i64()).unwrap_or(-1);
            if code != 0 {
                return Err(format!("iTick {code} · {}", s(body.get("msg"))));
            }
            let d = body.get("data").cloned().unwrap_or(Value::Null);
            if d.get("ld").and_then(|v| v.as_f64()).is_none() {
                return Err("iTick: no NQ price in the reply".into());
            }
            Ok(json!({"symbol": d.get("s"), "price": d.get("ld"), "change": d.get("ch"), "changePct": d.get("chp"), "time": d.get("t")}))
        }
        .await;
        let mut m = self.config.lock().unwrap().clone();
        match &outcome {
            Ok(q) => {
                m.insert("lastSuccess".into(), json!(now_ms()));
                m.insert("lastQuote".into(), q.clone());
                m.remove("lastError");
            }
            Err(e) => {
                m.insert("lastError".into(), Value::String(e.clone()));
            }
        }
        self.save(m)?;
        outcome.map(|q| json!({"quote": q, "status": self.status()}))
    }
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let svc = SVC.get_or_init(|| Arc::new(Svc::load(ctx.user_data.join("itick-settings.json")))).clone();
    for ch in ["itick:status", "itick:configure", "itick:remove", "itick:probe"] {
        let svc = svc.clone();
        r.handle(ch, move |c| {
            let svc = svc.clone();
            async move {
                let p = arg(&c, 0);
                Ok(envelope(match ch {
                    "itick:status" => Ok(svc.status()),
                    "itick:configure" => svc.configure(&p),
                    "itick:remove" => svc.remove(),
                    _ => svc.probe().await,
                }))
            }
        });
    }
}
