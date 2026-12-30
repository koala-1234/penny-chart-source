//! Port of sec-data.cjs: SEC EDGAR (ticker list, companyfacts, submissions) with gz caches in `sec-data-v1`, at most ~3 requests a second,
//! a cooldown after HTTP 403 / 429, and one shared job per cache key. No API key; EDGAR wants a contact in the User-Agent, which the JS side
//! keeps (sec-settings.json) and sends with every call in `Ctx`.
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::Mutex;

#[path = "fin_common.rs"]
mod fin;
use fin::*;

const UA: &str = "PennyChart/2.5.16";
const TTL: f64 = 6.0 * 3_600_000.0;

pub struct Ctx {
    pub contact: String,
    pub msgs: Msgs,
}
impl Ctx {
    pub fn parse(json: &str) -> Ctx {
        let v: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        Ctx {
            contact: g(&v, "contact").and_then(|k| k.as_str()).unwrap_or("").to_string(),
            msgs: g(&v, "msgs").and_then(|m| serde_json::to_string(m).ok()).map(|s| msgs_from(&s)).unwrap_or_default(),
        }
    }
    fn m(&self, k: &str) -> String {
        m(&self.msgs, k)
    }
}

pub struct SecData {
    dir: PathBuf,
    queue: Queue,
    meta: Mutex<Meta>,
    jobs: Jobs,
}

fn is_v1(v: &Value) -> bool {
    g(v, "version").and_then(|x| x.as_f64()) == Some(1.0)
}

impl SecData {
    pub fn new(root: &std::path::Path) -> Self {
        let dir = root.join("sec-data-v1");
        let _ = std::fs::create_dir_all(&dir);
        SecData { dir, queue: Queue::default(), meta: Mutex::new(Meta::default()), jobs: Jobs::default() }
    }
    pub fn state(&self) -> Value {
        self.meta.lock().unwrap().json()
    }
    /// configure() and probe() clear the cooldown
    pub fn reset_cooldown(&self) {
        self.meta.lock().unwrap().cooldown_until = 0;
    }
    pub async fn idle(&self) {
        self.jobs.idle(Some(&self.queue)).await
    }

    async fn request(&self, ctx: &Ctx, url: &str) -> Result<Value, String> {
        let mut next_at = self.queue.0.lock().await;
        if ctx.contact.is_empty() {
            return Err(ctx.m("ui.fca428ed32be"));
        }
        if now_ms() < self.meta.lock().unwrap().cooldown_until {
            return Err(ctx.m("ui.6bf7b10699ea"));
        }
        sleep_until(*next_at).await;
        *next_at = now_ms() + 350;
        let req = crate::http::Request::get(url).header("User-Agent", format!("{UA} {}", ctx.contact)).header("Accept", "application/json").header("Accept-Encoding", "gzip, deflate").timeout(25000);
        let r = fetch(req).await?;
        if !r.ok() {
            if r.status == 403 || r.status == 429 {
                let ra = js_str_to_number(r.header("retry-after").unwrap_or("null"));
                let ra = if ra.is_nan() || ra == 0.0 { 300.0 } else { ra };
                self.meta.lock().unwrap().cooldown_until = now_ms() + (60_000f64).max((900_000f64).min(ra * 1000.0)) as i64;
            }
            return Err(format!("SEC HTTP {}{}", r.status, if r.status == 403 { ctx.m("ui.299f933a53a9") } else { String::new() }));
        }
        let data = json_body(&r)?;
        let mut meta = self.meta.lock().unwrap();
        meta.last_success = Some(now_ms());
        meta.last_error.clear();
        Ok(data)
    }

    /// {version, fetchedAt, data, stale[, error]}
    async fn cached(&self, ctx: &Ctx, key: &str, url: &str, ttl: f64, force: bool) -> Result<Value, String> {
        let file = self.dir.join(format!("{key}.json.gz"));
        let saved = gz_read_json(&file);
        if let Some(s) = &saved {
            if is_v1(s) && !force && (now_ms() as f64 - js_to_number(g(s, "fetchedAt"))) < ttl {
                return Ok(spread(Some(s), vec![("stale", Some(Value::Bool(false)))]));
            }
        }
        let job = async {
            let attempt: Result<Value, String> = async {
                let data = self.request(ctx, url).await?;
                let mut out = Map::new();
                out.insert("version".into(), Value::from(1));
                out.insert("fetchedAt".into(), Value::from(now_ms()));
                out.insert("data".into(), data);
                let out = Value::Object(out);
                gz_write_json(&file, &out).map_err(|e| e.to_string())?;
                Ok(spread(Some(&out), vec![("stale", Some(Value::Bool(false)))]))
            }
            .await;
            match attempt {
                Ok(v) => Ok(v),
                Err(e) => {
                    self.meta.lock().unwrap().last_error = e.clone();
                    match &saved {
                        Some(s) if is_v1(s) => Ok(spread(Some(s), vec![("stale", Some(Value::Bool(true))), ("error", Some(sv(&e)))])),
                        _ => Err(e),
                    }
                }
            }
        };
        self.jobs.run(key, job).await
    }

    /// 4.0.9 chart events: the filing dates of 8-K reports that carry item 2.02 (results of operations = an earnings
    /// release), newest first, from the same cached submissions file `get` uses. Needs the contact like every EDGAR call.
    pub async fn earnings_dates(&self, ctx: &Ctx, symbol: &str) -> Result<Vec<String>, String> {
        let ticker = symbol.trim().to_uppercase();
        if !pattern_ok(&ticker, |c| c.is_ascii_uppercase(), |c| upper_digit(c) || c == '.' || c == '-', 15) {
            return Err(ctx.m("ui.4ae370717c20"));
        }
        let listing = self.cached(ctx, "tickers", "https://www.sec.gov/files/company_tickers_exchange.json", 7.0 * 86_400_000.0, false).await?;
        let table = g(&listing, "data");
        let (Some(fields), Some(data)) = (gp(table, "fields").and_then(|f| f.as_array()), gp(table, "data").and_then(|f| f.as_array())) else { return Err(ctx.m("ui.d0675398706a")) };
        let idx = |name: &str| fields.iter().position(|f| f.as_str() == Some(name));
        let (Some(ci), Some(ti)) = (idx("cik"), idx("ticker")) else { return Err(ctx.m("ui.78e2821de53c")) };
        let norm = |s: &str| s.replace('.', "-");
        let want = norm(&ticker);
        let Some(row) = data.iter().find(|r| norm(&js_string(fin::at(Some(r), ti))) == want) else { return Ok(vec![]) };
        let cik = format!("{:0>10}", js_string(fin::at(Some(row), ci)));
        if cik.len() != 10 || !cik.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(vec![]);
        }
        let submission = self.cached(ctx, &format!("{cik}-submissions"), &format!("https://data.sec.gov/submissions/CIK{cik}.json"), TTL, false).await?;
        let recent = g(&submission, "data").and_then(|d| gp(Some(d), "filings")).and_then(|f| gp(Some(f), "recent"));
        let col = |k: &str| recent.and_then(|r| gp(Some(r), k)).and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let (forms, dates, items) = (col("form"), col("filingDate"), col("items"));
        let mut out: Vec<String> = Vec::new();
        for (i, form) in forms.iter().enumerate() {
            if form.as_str() != Some("8-K") || !items.get(i).and_then(|v| v.as_str()).is_some_and(|t| t.split(',').any(|x| x.trim() == "2.02")) {
                continue;
            }
            if let Some(d) = dates.get(i).and_then(|v| v.as_str()).filter(|d| d.len() == 10) {
                if out.last().map(String::as_str) != Some(d) {
                    out.push(d.to_string());
                }
            }
        }
        Ok(out)
    }

    pub async fn get(&self, ctx: &Ctx, params: &Value) -> Result<Value, String> {
        let ticker = str_or_empty(g(params, "symbol")).to_uppercase();
        let force = truthy(g(params, "force"));
        if !pattern_ok(&ticker, |c| c.is_ascii_uppercase(), |c| upper_digit(c) || c == '.' || c == '-', 15) {
            return Err(ctx.m("ui.4ae370717c20"));
        }
        let listing = self.cached(ctx, "tickers", "https://www.sec.gov/files/company_tickers_exchange.json", 7.0 * 86_400_000.0, force).await?;
        let table = g(&listing, "data");
        let (Some(fields), Some(data)) = (gp(table, "fields").and_then(|f| f.as_array()), gp(table, "data").and_then(|f| f.as_array())) else { return Err(ctx.m("ui.d0675398706a")) };
        let idx = |name: &str| fields.iter().position(|f| f.as_str() == Some(name));
        let (Some(ci), Some(ti)) = (idx("cik"), idx("ticker")) else { return Err(ctx.m("ui.78e2821de53c")) };
        let norm = |s: &str| s.replace('.', "-");
        let want = norm(&ticker);
        let same = |v: Option<&Value>| norm(&js_string(v)) == want;
        let Some(row) = data.iter().find(|r| same(fin::at(Some(r), ti))) else { return Err(format!("{ticker}{}", ctx.m("ui.e7ae89210967"))) };
        let cik = format!("{:0>10}", js_string(fin::at(Some(row), ci)));
        if cik.len() != 10 || !cik.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ctx.m("ui.554a3bed4ea8"));
        }
        let facts = self.cached(ctx, &format!("{cik}-facts"), &format!("https://data.sec.gov/api/xbrl/companyfacts/CIK{cik}.json"), TTL, force).await?;
        let submission = self.cached(ctx, &format!("{cik}-submissions"), &format!("https://data.sec.gov/submissions/CIK{cik}.json"), TTL, force).await?;
        let sub = g(&submission, "data").cloned().unwrap_or(Value::Null);
        let as_of = iso(now_ms());
        let built = crate::sec_financials::build_financials(g(&facts, "data").unwrap_or(&Value::Null), &sub, Some(&as_of), &ctx.m("en103.main.secFin.notice"));
        let fetched = match (num(g(&facts, "fetchedAt")), num(g(&submission, "fetchedAt"))) {
            (Some(a), Some(b)) => fval(a.min(b)),
            _ => Value::Null,
        };
        let flag = |v: &Value, k: &str| g(v, k).map_or(false, |x| truthy(Some(x)));
        let stale = flag(&listing, "stale") || flag(&facts, "stale") || flag(&submission, "stale");
        let error = first_truthy(&[g(&listing, "error"), g(&facts, "error"), g(&submission, "error")]);
        let exchanges = g(&sub, "exchanges");
        let found = g(&sub, "tickers").and_then(|t| t.as_array()).and_then(|t| t.iter().position(|s| same(Some(s))));
        let exchange = first_truthy(&[found.and_then(|i| fin::at(exchanges, i)), fin::at(exchanges, 0)]);
        Ok(spread(
            Some(&built),
            vec![("symbol", Some(sv(&ticker))), ("cik", Some(sv(&cik))), ("fetchedAt", Some(fetched)), ("stale", Some(Value::Bool(stale))), ("error", Some(error)), ("exchange", Some(exchange))],
        ))
    }
}
