//! Port of yahoo-auth.cjs: Yahoo cookie + crumb shared by the quote API (market_widgets feed delay) and the options chain.
//! fc.yahoo.com sets the cookie (its own reply is a 404, expected), getcrumb turns it into a crumb; kept 6 h, reset() drops it.
use crate::http::{send, Request};
use serde_json::Value;
use std::sync::Mutex;

#[path = "mkt_util.rs"]
mod util;
#[path = "prefs_jsjson.rs"]
mod jsjson;
pub use util::JsErr;
use util::{enc, now_ms, Flight};

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130 Safari/537.36";
const KEEP_MS: f64 = 6.0 * 3600e3;

#[derive(Clone, Debug)]
pub struct Auth {
    pub at: f64,
    pub cookie: String,
    pub crumb: String,
}

static AUTH: Mutex<Option<Auth>> = Mutex::new(None);
fn flight() -> &'static Flight<Result<Auth, JsErr>> {
    static F: std::sync::OnceLock<Flight<Result<Auth, JsErr>>> = std::sync::OnceLock::new();
    F.get_or_init(Flight::new)
}

async fn fetch_crumb() -> Result<Auth, JsErr> {
    let r = send(Request::get("https://fc.yahoo.com").header("User-Agent", UA).timeout(12000).manual_redirect()).await?;
    let cookie = r.set_cookies.iter().map(|c| c.split(';').next().unwrap_or("").to_string()).collect::<Vec<_>>().join("; ");
    let r2 = send(Request::get("https://query2.finance.yahoo.com/v1/test/getcrumb").header("User-Agent", UA).header("Cookie", cookie.clone()).timeout(12000)).await?;
    let crumb = jsjson::trim(&r2.text()).to_string();
    // JS /[<{\s]/: markup or JSON instead of a crumb, or any white space inside
    if cookie.is_empty() || crumb.is_empty() || crumb.chars().any(|c| c == '<' || c == '{' || jsjson::is_js_ws(c)) {
        return Err(JsErr::new("Yahoo crumb"));
    }
    let a = Auth { at: now_ms(), cookie, crumb };
    *AUTH.lock().unwrap() = Some(a.clone());
    Ok(a)
}

pub async fn crumb() -> Result<Auth, JsErr> {
    if let Some(a) = AUTH.lock().unwrap().clone() {
        if now_ms() - a.at < KEEP_MS {
            return Ok(a);
        }
    }
    flight().run("crumb", fetch_crumb()).await
}

pub fn reset() {
    *AUTH.lock().unwrap() = None;
}

/// GET a JSON Yahoo URL with the crumb; one retry with a fresh crumb on 401. Returns the body text (the caller parses, like r.json()).
pub async fn get_text(url: &str) -> Result<String, JsErr> {
    for i in 0..2 {
        let a = crumb().await?;
        let full = format!("{}{}crumb={}", url, if url.contains('?') { '&' } else { '?' }, enc(&a.crumb));
        let r = send(Request::get(full).header("User-Agent", UA).header("Cookie", a.cookie).timeout(15000)).await?;
        if r.status == 401 && i == 0 {
            reset();
            continue;
        }
        if !r.ok() {
            return Err(JsErr::http(r.status));
        }
        return Ok(r.text());
    }
    unreachable!()
}

pub async fn get_json(url: &str) -> Result<Value, JsErr> {
    Ok(serde_json::from_str(&get_text(url).await?).map_err(|e| JsErr::new(e.to_string()))?)
}
