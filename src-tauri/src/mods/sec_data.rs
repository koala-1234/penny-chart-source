//! Port of the `sec-data.cjs` glue (`rust-host/proxy/sec-data.cjs`): `sec:status|configure|company|probe` and the
//! service financial-data uses (`app.pennySEC`): status(), configure(), get(), idle(). EDGAR requests, caches, the ~3/s
//! queue and the cooldown are `penny_core::sec_data`; the contact lives in userData/sec-settings.json like the JS.
//! Differences: `String.prototype.trim` is approximated by Rust's Unicode trim plus U+FEFF.
use super::main_locale::l;
use super::market_common::{arg, msgs_json, or_obj, truthy, write_replace};
use crate::ipc::{Ctx, Router};
use penny_core::sec_data::{Ctx as SecCtx, SecData};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

const KEYS: [&str; 9] = [
    "ui.fca428ed32be",
    "ui.6bf7b10699ea",
    "ui.299f933a53a9",
    "ui.4ae370717c20",
    "ui.d0675398706a",
    "ui.78e2821de53c",
    "ui.e7ae89210967",
    "ui.554a3bed4ea8",
    "en103.main.secFin.notice",
];

pub struct Sec {
    core: SecData,
    dir: PathBuf,
    file: PathBuf,
    config: Mutex<Map<String, Value>>,
}
static SVC: OnceLock<Arc<Sec>> = OnceLock::new();

pub fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// The e-mail pattern of the JS (`/^[A-Z0-9.!#$%&'*+\/=?^_`{|}~-]+@[A-Z0-9.-]+\.[A-Z]{2,}$/i`, ASCII only).
fn email_ok(t: &str) -> bool {
    let local_ok = |c: char| c.is_ascii_alphanumeric() || ".!#$%&'*+/=?^_`{|}~-".contains(c);
    let Some(at) = t.find('@') else { return false };
    let (local, domain) = (&t[..at], &t[at + 1..]);
    if local.is_empty() || !local.chars().all(local_ok) {
        return false;
    }
    // [A-Z0-9.-]+\.[A-Z]{2,}$ : backtracking finds some '.' after which only 2+ letters follow
    if !domain.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
        return false;
    }
    let Some(dot) = domain.rfind('.') else { return false };
    let tld = &domain[dot + 1..];
    dot > 0 && tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
}

impl Sec {
    fn new(root: &std::path::Path) -> Sec {
        let dir = root.join("sec-data-v1");
        let _ = std::fs::create_dir_all(&dir);
        let file = root.join("sec-settings.json");
        let mut config = Map::new();
        config.insert("contact".into(), json!(""));
        if let Some(o) = penny_core::user_json::read_object(&file) {
            for (k, v) in o {
                config.insert(k, v);
            }
        }
        Sec { core: SecData::new(root), dir, file, config: Mutex::new(config) }
    }
    fn contact(&self) -> Value {
        self.config.lock().unwrap().get("contact").cloned().unwrap_or(Value::Null)
    }
    pub fn status(&self) -> Value {
        let s = self.core.state();
        let contact = self.contact();
        json!({"configured": truthy(&contact), "contact": contact, "lastSuccess": s["lastSuccess"], "lastError": s["lastError"],
            "cooldownUntil": s["cooldownUntil"], "folder": self.dir.to_string_lossy(), "requestsPerSecond": 3, "source": l("ui.ec996fd8b6fd")})
    }
    fn save(&self, next: Map<String, Value>) -> Result<(), String> {
        write_replace(&self.file, Value::Object(next.clone()).to_string().as_bytes())?;
        *self.config.lock().unwrap() = next;
        Ok(())
    }
    /// configure({contact, clear=false})
    pub fn configure(&self, p: &Value) -> Result<Value, String> {
        if truthy(p.get("clear").unwrap_or(&Value::Null)) {
            let mut m = Map::new();
            m.insert("contact".into(), json!(""));
            self.save(m)?;
            return Ok(self.status());
        }
        let c = p.get("contact").cloned().unwrap_or(Value::Null);
        let raw = if truthy(&c) { crate::jsutil::js_string(&c) } else { String::new() };
        let text = js_trim(&raw).to_string();
        if !email_ok(&text) || crate::jsutil::len16(&text) > 180 {
            return Err(l("ui.fce1e89385fb"));
        }
        let mut m = Map::new();
        m.insert("contact".into(), Value::String(text));
        self.save(m)?;
        self.core.reset_cooldown();
        Ok(self.status())
    }
    pub async fn get(&self, p: &Value) -> Result<Value, String> {
        let contact = self.contact();
        let ctx = SecCtx::parse(&json!({"contact": contact, "msgs": serde_json::from_str::<Value>(&msgs_json(&KEYS)).unwrap_or(Value::Null)}).to_string());
        self.core.get(&ctx, p).await
    }
    /// 4.0.9: 8-K item 2.02 filing dates for the chart's earnings marks; empty when no contact is set (no EDGAR call then).
    pub async fn earnings_dates(&self, symbol: &str) -> Vec<String> {
        let contact = self.contact();
        if !truthy(&contact) {
            return vec![];
        }
        let ctx = SecCtx::parse(&json!({"contact": contact, "msgs": serde_json::from_str::<Value>(&msgs_json(&KEYS)).unwrap_or(Value::Null)}).to_string());
        self.core.earnings_dates(&ctx, symbol).await.unwrap_or_default()
    }
    pub async fn probe(&self) -> Result<Value, String> {
        self.core.reset_cooldown();
        let r = self.get(&json!({"symbol": "NVDA", "force": true})).await?;
        let Some(values) = r.get("values").filter(|v| v.is_object()) else {
            return Err("Cannot read properties of undefined (reading 'salesQ1')".into());
        };
        let mut out = json!({"symbol": r.get("symbol"), "cik": r.get("cik"), "qEnd": r.get("qEnd"), "sales": values.get("salesQ1"), "eps": values.get("epsQ1"), "stale": r.get("stale")});
        if let (Some(o), Value::Object(s)) = (out.as_object_mut(), self.status()) {
            for (k, v) in s {
                o.insert(k, v);
            }
        }
        Ok(out)
    }
    pub async fn idle(&self) {
        self.core.idle().await
    }
}

/// `app.pennySEC` (created on first use with the host's userData).
pub fn service(ctx: &Ctx) -> Arc<Sec> {
    SVC.get_or_init(|| Arc::new(Sec::new(&ctx.user_data))).clone()
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let api = service(ctx);
    for name in ["sec:status", "sec:configure", "sec:company", "sec:probe"] {
        let api = api.clone();
        r.handle(name, move |c| {
            let api = api.clone();
            async move {
                let p = or_obj(arg(&c, 0));
                let r = match name {
                    "sec:status" => Ok(api.status()),
                    "sec:configure" => api.configure(&p),
                    "sec:company" => api.get(&p).await,
                    _ => api.probe().await,
                };
                Ok(super::market_common::envelope(r))
            }
        });
    }
}
