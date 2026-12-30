//! Port of fmp-data.cjs: Financial Modeling Prep statements (profile, income / balance / cash flow, shares-float) with a 6 h gz cache per symbol,
//! one request per second, a cooldown after HTTP 429, and one shared job per symbol.
//! The API key and the enabled flag live in JS (safeStorage, fmp-settings.json) and arrive with every call in `Ctx`; the key never appears in a message.
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Mutex;

#[path = "fin_common.rs"]
mod fin;
use fin::*;

const BASE: &str = "https://financialmodelingprep.com/stable/";
const ENDPOINTS: [&str; 5] = ["profile", "shares-float", "income-statement", "balance-sheet-statement", "cash-flow-statement"];
const TTL: f64 = 6.0 * 3_600_000.0;

pub struct Ctx {
    pub key: String,
    pub enabled: bool,
    pub msgs: Msgs,
}
impl Ctx {
    pub fn parse(json: &str) -> Ctx {
        let v: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        Ctx {
            key: g(&v, "key").and_then(|k| k.as_str()).unwrap_or("").to_string(),
            enabled: g(&v, "enabled").and_then(|k| k.as_bool()).unwrap_or(true),
            msgs: g(&v, "msgs").and_then(|m| serde_json::to_string(m).ok()).map(|s| msgs_from(&s)).unwrap_or_default(),
        }
    }
    fn m(&self, k: &str) -> String {
        m(&self.msgs, k)
    }
}

pub struct FmpData {
    dir: PathBuf,
    queue: Queue,
    meta: Mutex<Meta>,
    jobs: Jobs,
}

fn valid_symbol(s: &str) -> bool {
    pattern_ok(s, upper_digit, |c| upper_digit(c) || matches!(c, '.' | '^' | '-'), 19)
}
fn symbol_of(p: &Value) -> String {
    js_trim(&str_or_empty(g(p, "symbol"))).to_uppercase()
}
fn today(now: i64) -> String {
    ymd(now)
}

impl FmpData {
    pub fn new(root: &std::path::Path) -> Self {
        let dir = root.join("fmp-data-v1");
        let _ = std::fs::create_dir_all(&dir);
        FmpData { dir, queue: Queue::default(), meta: Mutex::new(Meta::default()), jobs: Jobs::default() }
    }
    pub fn state(&self) -> Value {
        self.meta.lock().unwrap().json()
    }
    /// configure(): lastError and cooldown cleared; remove(): lastError only
    pub fn reset(&self, cooldown_too: bool) {
        let mut m = self.meta.lock().unwrap();
        m.last_error.clear();
        if cooldown_too {
            m.cooldown_until = 0;
        }
    }
    pub async fn idle(&self) {
        self.jobs.idle(Some(&self.queue)).await
    }

    fn safe_error(&self, e: &str, secret: &str, ctx: &Ctx) -> String {
        let s = e.replace(if secret.is_empty() { "__no_key__" } else { secret }, &ctx.m("ui.a4d194fca9ed"));
        slice_utf16(&mask_param(&s, "apikey", &ctx.m("ui.81c8b1d135ea")), 240)
    }

    async fn request(&self, ctx: &Ctx, endpoint: &str, params: &[(&str, String)]) -> Result<Value, String> {
        if !ENDPOINTS.contains(&endpoint) {
            return Err(ctx.m("ui.d50f77d73b5e"));
        }
        let mut next_at = self.queue.0.lock().await;
        if ctx.key.is_empty() || !ctx.enabled {
            return Err(ctx.m("ui.cf79ca907c15"));
        }
        if now_ms() < self.meta.lock().unwrap().cooldown_until {
            return Err(ctx.m("ui.1b2b4dd0e42c"));
        }
        sleep_until(*next_at).await;
        *next_at = now_ms() + 1000;
        let mut q: Vec<(&str, String)> = params.to_vec();
        q.push(("apikey", ctx.key.clone()));
        let url = format!("{BASE}{endpoint}?{}", crate::http::query(&q));
        let result: Result<Value, String> = async {
            let r = fetch(crate::http::Request::get(url).header("Accept", "application/json").timeout(25000)).await?;
            if !r.ok() {
                if r.status == 429 {
                    let ra = js_str_to_number(r.header("retry-after").unwrap_or("null"));
                    let ra = if ra.is_nan() || ra == 0.0 { 60.0 } else { ra };
                    self.meta.lock().unwrap().cooldown_until = now_ms() + (86_400_000f64).min((60_000f64).max(ra * 1000.0)) as i64;
                }
                return Err(match r.status {
                    401 => ctx.m("ui.563e5dd3f9d1"),
                    403 => ctx.m("ui.93c0dc5fedcb"),
                    429 => ctx.m("ui.0efba2b8b3a4"),
                    s => format!("FMP HTTP {s}"),
                });
            }
            let data = json_body(&r)?;
            if !data.is_array() {
                let msg = first_truthy(&[g(&data, "Error Message"), g(&data, "error")]);
                return Err(if msg.is_null() { ctx.m("ui.96d0c2c9a9e4") } else { js_string(Some(&msg)) });
            }
            Ok(data)
        }
        .await;
        let mut meta = self.meta.lock().unwrap();
        match result {
            Ok(d) => {
                meta.last_success = Some(now_ms());
                meta.last_error.clear();
                Ok(d)
            }
            Err(e) => {
                meta.last_error = self.safe_error(&e, &ctx.key, ctx);
                Err(meta.last_error.clone())
            }
        }
    }

    fn fresh(saved: &Option<Value>) -> Option<&Value> {
        let s = saved.as_ref()?;
        let ok = g(s, "version").and_then(|v| v.as_f64()) == Some(1.0) && (now_ms() as f64 - js_to_number(g(s, "fetchedAt"))) < TTL;
        ok.then_some(s)
    }
    fn is_v1(saved: &Option<Value>) -> bool {
        saved.as_ref().map_or(false, |s| g(s, "version").and_then(|v| v.as_f64()) == Some(1.0))
    }
    fn out(saved: &Value, stale: bool, error: Option<&str>) -> Value {
        let mut extras = vec![("fetchedAt", g(saved, "fetchedAt").cloned()), ("stale", Some(Value::Bool(stale)))];
        if let Some(e) = error {
            extras.push(("error", Some(sv(e))));
        }
        spread(g(saved, "data"), extras)
    }
    fn envelope(data: &Value, fetched: i64) -> Value {
        json!({"version": 1, "fetchedAt": fetched, "data": data})
    }

    /// `get`, `profile`, `sharesFloat` of the JS service: `params` is {symbol, force}
    pub async fn get(&self, ctx: &Ctx, params: &Value) -> Result<Value, String> {
        let symbol = symbol_of(params);
        if !valid_symbol(&symbol) {
            return Err(ctx.m("ui.536e606aa4e3"));
        }
        let target = self.dir.join(format!("{symbol}.json.gz"));
        let saved = gz_read_json(&target);
        if !truthy(g(params, "force")) {
            if let Some(s) = Self::fresh(&saved) {
                return Ok(Self::out(s, false, None));
            }
        }
        let job = async {
            let attempt: Result<Value, String> = async {
                let profile = self.request(ctx, "profile", &[("symbol", symbol.clone())]).await?;
                let quarterly = self.request(ctx, "income-statement", &[("symbol", symbol.clone()), ("period", "quarter".into()), ("limit", "17".into())]).await?;
                let annual = self.request(ctx, "income-statement", &[("symbol", symbol.clone()), ("period", "annual".into()), ("limit", "7".into())]).await?;
                let (mut balance, mut cashflow, mut warnings) = (json!([]), json!([]), Vec::new());
                for (endpoint, name) in [("balance-sheet-statement", "balance"), ("cash-flow-statement", "cashflow")] {
                    let limit = if name == "balance" { "5" } else { "4" };
                    match self.request(ctx, endpoint, &[("symbol", symbol.clone()), ("period", "quarter".into()), ("limit", limit.into())]).await {
                        Ok(rows) => {
                            if name == "balance" { balance = rows } else { cashflow = rows }
                        }
                        Err(e) => warnings.push(sv(&e)),
                    }
                }
                let input = json!({"symbol": symbol, "profile": profile, "quarterly": quarterly, "annual": annual, "balance": balance, "cashflow": cashflow});
                let mut data = crate::fmp_financials::build_financials(&input, now_ms(), &ctx.m("en103.main.fmpFin.notice"));
                let empty = |k: &str| g(&input, k).and_then(|a| a.as_array()).map_or(true, |a| a.is_empty());
                if empty("profile") && empty("quarterly") && empty("annual") {
                    return Err(format!("{symbol}{}", ctx.m("ui.cd787f23bc5b")));
                }
                data.as_object_mut().unwrap().insert("warnings".into(), Value::Array(warnings));
                let fetched = now_ms();
                gz_write_json(&target, &Self::envelope(&data, fetched)).map_err(|e| e.to_string())?;
                Ok(spread(Some(&data), vec![("fetchedAt", Some(Value::from(fetched))), ("stale", Some(Value::Bool(false)))]))
            }
            .await;
            self.settle(attempt, &saved)
        };
        self.jobs.run(&symbol, job).await
    }

    pub async fn profile(&self, ctx: &Ctx, params: &Value) -> Result<Value, String> {
        let symbol = symbol_of(params);
        if !valid_symbol(&symbol) {
            return Err(ctx.m("ui.536e606aa4e3"));
        }
        let target = self.dir.join(format!("{symbol}.profile.json.gz"));
        let saved = gz_read_json(&target);
        let key = format!("profile:{symbol}");
        if !truthy(g(params, "force")) {
            if let Some(s) = Self::fresh(&saved) {
                return Ok(Self::out(s, false, None));
            }
        }
        let job = async {
            let attempt: Result<Value, String> = async {
                let rows = self.request(ctx, "profile", &[("symbol", symbol.clone())]).await?;
                if rows.as_array().map_or(true, |r| r.is_empty()) {
                    return Err(format!("{symbol}{}", ctx.m("ui.15aa8afe2846")));
                }
                let mut data = crate::fmp_financials::build_financials(&json!({"symbol": symbol, "profile": rows}), now_ms(), &ctx.m("en103.main.fmpFin.notice"));
                data.as_object_mut().unwrap().insert("source".into(), sv(&ctx.m("ui.4f2988589539")));
                let fetched = now_ms();
                gz_write_json(&target, &Self::envelope(&data, fetched)).map_err(|e| e.to_string())?;
                Ok(spread(Some(&data), vec![("fetchedAt", Some(Value::from(fetched))), ("stale", Some(Value::Bool(false)))]))
            }
            .await;
            self.settle(attempt, &saved)
        };
        self.jobs.run(&key, job).await
    }

    pub async fn shares_float(&self, ctx: &Ctx, params: &Value) -> Result<Value, String> {
        let symbol = symbol_of(params);
        if !pattern_ok(&symbol, |c| c.is_ascii_uppercase(), |c| upper_digit(c) || matches!(c, '.' | '^' | '-'), 19) {
            return Err(ctx.m("en103.main.fmpData.ticker"));
        }
        let target = self.dir.join(format!("{symbol}.float.json.gz"));
        let saved = gz_read_json(&target);
        let key = format!("float:{symbol}");
        if !truthy(g(params, "force")) {
            if let Some(s) = Self::fresh(&saved) {
                return Ok(Self::out(s, false, None));
            }
        }
        let job = async {
            let attempt: Result<Value, String> = async {
                let rows = self.request(ctx, "shares-float", &[("symbol", symbol.clone())]).await?;
                let Some(p) = rows.as_array().and_then(|a| a.iter().find(|r| g(r, "symbol").and_then(|s| s.as_str()) == Some(symbol.as_str()))) else { return Err(ctx.m("en103.main.fmpData.none")) };
                let positive = |k: &str| num(g(p, k)).filter(|v| *v > 0.0);
                let as_of = g(p, "date").and_then(|d| d.as_str()).map(|d| slice_utf16(d, 10)).filter(|d| !d.is_empty()).unwrap_or_else(|| today(now_ms()));
                let mut values = Map::new();
                values.insert("floatShares".into(), nv(positive("floatShares")));
                values.insert("outstandingShares".into(), nv(positive("outstandingShares")));
                let data = json!({"symbol": symbol, "source": "FMP shares-float", "asOf": as_of, "values": Value::Object(values)});
                let fetched = now_ms();
                gz_write_json(&target, &Self::envelope(&data, fetched)).map_err(|e| e.to_string())?;
                Ok(spread(Some(&data), vec![("fetchedAt", Some(Value::from(fetched))), ("stale", Some(Value::Bool(false)))]))
            }
            .await;
            self.settle(attempt, &saved)
        };
        self.jobs.run(&key, job).await
    }

    /// the `catch` of every job: a saved version-1 record is returned as stale with the error, otherwise the error is thrown
    fn settle(&self, attempt: Result<Value, String>, saved: &Option<Value>) -> Result<Value, String> {
        match attempt {
            Ok(v) => Ok(v),
            Err(e) if Self::is_v1(saved) => Ok(Self::out(saved.as_ref().unwrap(), true, Some(&e))),
            Err(e) => Err(e),
        }
    }

    pub async fn probe(&self, ctx: &Ctx) -> Result<Value, String> {
        self.request(ctx, "profile", &[("symbol", "AAPL".into())]).await.map(|_| Value::Null)
    }
}
