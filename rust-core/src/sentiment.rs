//! Port of sentiment.cjs: CNN Fear & Greed from the public page, last good value kept in market-sentiment.json.
//! One `Sentiment` per createSentiment(app) call (own 30 min memory cache, shared file), as in the JS factory.
use crate::http::{send, Request};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::Mutex;

#[path = "mkt_util.rs"]
mod util;
#[path = "prefs_jsjson.rs"]
mod jsjson;
pub use util::JsErr;
use util::{now_ms, Flight, Strings};

const TTL_MS: f64 = 30.0 * 60.0 * 1000.0;
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124 Safari/537.36";
static STR: Strings = Strings::new();

/// texts of main-locale the module uses (key en103.main.sentiment.format)
pub fn set_strings(json: &str) {
    STR.set(json);
}

pub struct Sentiment {
    file: Option<PathBuf>,
    cache: Mutex<Option<(f64, Value)>>,
    flight: Flight<Value>,
}

async fn fear_greed() -> Result<Value, JsErr> {
    let r = send(
        Request::get("https://production.dataviz.cnn.io/index/fearandgreed/graphdata")
            .header("User-Agent", UA)
            .header("Origin", "https://edition.cnn.com")
            .header("Referer", "https://edition.cnn.com/")
            .header("Accept", "application/json")
            .timeout(15000),
    )
    .await?;
    if !r.ok() {
        return Err(JsErr::http(r.status));
    }
    let body = r.json()?;
    let f = body.get("fear_and_greed");
    let score_ok = matches!(f.and_then(|f| f.get("score")), Some(Value::Number(n)) if n.as_f64().map_or(false, f64::is_finite));
    if !score_ok {
        return Err(JsErr::new(STR.l("en103.main.sentiment.format")));
    }
    let f = f.unwrap();
    let g = |k: &str| f.get(k);
    let mut o = Map::new();
    o.insert("score".into(), g("score").cloned().unwrap());
    // String(x || ''): a falsy value becomes ''
    let s = |k: &str| if jsjson::truthy(g(k)) { jsjson::to_js_string(g(k).unwrap()) } else { String::new() };
    o.insert("rating".into(), Value::String(s("rating")));
    o.insert("date".into(), Value::String(jsjson::slice_utf16(&s("timestamp"), 10)));
    // undefined stays absent (JSON.stringify drops it, and so does the object the renderer reads)
    for (out, key) in [("previousClose", "previous_close"), ("week", "previous_1_week"), ("month", "previous_1_month"), ("year", "previous_1_year")] {
        if let Some(v) = g(key) {
            o.insert(out.into(), v.clone());
        }
    }
    Ok(Value::Object(o))
}

impl Sentiment {
    pub fn new(file: Option<PathBuf>) -> Self {
        Sentiment { file, cache: Mutex::new(None), flight: Flight::new() }
    }

    fn saved(&self) -> Value {
        self.file.as_ref().and_then(|f| jsjson::read_json(f)).unwrap_or_else(|| Value::Object(Map::new()))
    }

    /// {fearGreed, errors}; a failed fetch gives the saved value marked stale, or null
    pub async fn load(&self, force: bool) -> Value {
        if !force {
            if let Some((at, data)) = self.cache.lock().unwrap().as_ref() {
                if now_ms() - at < TTL_MS {
                    return data.clone();
                }
            }
        }
        self.flight
            .run("load", async {
                let mut errors = Map::new();
                let fg = match fear_greed().await {
                    Ok(v) => {
                        if let Some(f) = &self.file {
                            let text = util::stringify(&serde_json::json!({ "fearGreed": v }));
                            let _ = std::fs::write(f, text);
                        }
                        let data = serde_json::json!({"fearGreed": v, "errors": {}});
                        *self.cache.lock().unwrap() = Some((now_ms(), data.clone()));
                        return data;
                    }
                    Err(e) => {
                        errors.insert("fearGreed".into(), Value::String(if e.message.is_empty() { "Error".into() } else { e.message }));
                        match self.saved().get("fearGreed") {
                            Some(Value::Object(old)) => {
                                let mut o = old.clone();
                                o.insert("stale".into(), Value::Bool(true));
                                Value::Object(o)
                            }
                            Some(v) if jsjson::truthy(Some(v)) => serde_json::json!({"stale": true}),
                            _ => Value::Null,
                        }
                    }
                };
                serde_json::json!({"fearGreed": fg, "errors": Value::Object(errors)})
            })
            .await
    }
}

pub fn text(v: &Value) -> String {
    util::stringify(v)
}
