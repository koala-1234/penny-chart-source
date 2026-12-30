//! Port of the `financial-data.cjs` glue (`rust-host/proxy/financial-data.cjs`) and of the settings / key halves of
//! `fmp-data.cjs` and `dart-data.cjs` (their proxies), whose channels financial-data registers:
//! `compass:metadata|logos`, `symbol:logos`, `financial:export|import|status|settings|configure|company`,
//! `fmp:status|configure|remove|probe|company|profile|shares-float`, `dart:configure|remove|probe`, `asset:profile`.
//! Data work is penny_core (financial_data, fmp_data, dart_data, financial_bundle, yahoo_auth); the source choice of
//! `financial:company`, the settings files (financial-/fmp-/dart-settings.json) and the API keys (safeStorage = DPAPI,
//! see market_common::secure) are here. `fmp()` / `dart()` hand the services to later ports (toss-backend uses them).
//! Differences: the Yahoo fund card's JSON errors carry serde's text instead of V8's SyntaxError text.
use super::main_locale::{l, t};
use super::market_common::{arg, envelope, msgs_json, now_ms, or_obj, secure, truthy, write_replace};
use super::sec_data;
use crate::ipc::{Ctx, Router};
use penny_core::{dart_data, financial_bundle, financial_data as core, fmp_data};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

const FMP_BASE: &str = "https://financialmodelingprep.com/stable/";
const DART_BASE: &str = "https://opendart.fss.or.kr/api/";
const FMP_KEYS: [&str; 16] = [
    "ui.d50f77d73b5e", "ui.cf79ca907c15", "ui.1b2b4dd0e42c", "ui.563e5dd3f9d1", "ui.93c0dc5fedcb", "ui.0efba2b8b3a4", "ui.96d0c2c9a9e4", "ui.536e606aa4e3",
    "ui.15aa8afe2846", "ui.cd787f23bc5b", "ui.4f2988589539", "ui.a4d194fca9ed", "ui.81c8b1d135ea", "en103.main.fmpData.ticker", "en103.main.fmpData.none", "en103.main.fmpFin.notice",
];
const DART_KEYS: [&str; 9] = [
    "en103.main.dart.corpFile", "en103.main.dart.keyMask", "en103.main.dart.respFormat", "en103.main.dart.saveKey", "en103.main.dart.notListed",
    "en103.main.dart.codeCheck", "en103.main.dart.noStatements", "en103.main.dart.source", "en103.main.fmpFin.notice",
];
const BUNDLE_KEYS: [&str; 7] = [
    "en103.main.finbundle.tooMany", "en103.main.finbundle.format", "en103.main.finbundle.entry", "en103.main.finbundle.integrity",
    "en103.main.finbundle.corrupt", "en103.main.finbundle.cache", "en103.main.finbundle.path",
];

fn msgs_value(keys: &[&str]) -> Value {
    serde_json::from_str(&msgs_json(keys)).unwrap_or(Value::Null)
}
fn read_map(file: &std::path::Path) -> Map<String, Value> {
    penny_core::user_json::read_object(file).unwrap_or_default()
}
fn save_map(file: &std::path::Path, m: &Map<String, Value>) -> Result<(), String> {
    write_replace(file, Value::Object(m.clone()).to_string().as_bytes())
}

// ------------------------------------------------------------------ fmp-data (settings + key; data in penny_core)
pub struct Fmp {
    core: fmp_data::FmpData,
    dir: PathBuf,
    file: PathBuf,
    config: Mutex<Map<String, Value>>,
}
impl Fmp {
    fn new(root: &std::path::Path) -> Fmp {
        let dir = root.join("fmp-data-v1");
        let _ = std::fs::create_dir_all(&dir);
        let file = root.join("fmp-settings.json");
        let mut config = Map::new();
        config.insert("enabled".into(), json!(true));
        for (k, v) in read_map(&file) {
            config.insert(k, v);
        }
        Fmp { core: fmp_data::FmpData::new(root), dir, file, config: Mutex::new(config) }
    }
    fn key(&self) -> String {
        match self.config.lock().unwrap().get("apiKeyEncrypted") {
            Some(v) if truthy(v) => secure::decrypt(&crate::jsutil::js_string(v)),
            _ => String::new(),
        }
    }
    fn enabled(&self) -> bool {
        self.config.lock().unwrap().get("enabled") != Some(&json!(false))
    }
    pub fn status(&self) -> Value {
        let s = self.core.state();
        json!({"configured": !self.key().is_empty(), "enabled": self.enabled(), "lastSuccess": s["lastSuccess"], "lastError": s["lastError"],
            "cooldownUntil": s["cooldownUntil"], "folder": self.dir.to_string_lossy(), "source": "FMP", "base": FMP_BASE})
    }
    pub fn configure(&self, p: &Value) -> Result<Value, String> {
        let mut next = self.config.lock().unwrap().clone();
        if let Some(e) = p.get("enabled") {
            next.insert("enabled".into(), json!(truthy(e)));
        }
        if let Some(k) = p.get("apiKey") {
            let text = crate::jsutil::js_string(k);
            let value = sec_data::js_trim(&text).to_string();
            if !value.is_empty() {
                let n = value.len();
                if !(8..=256).contains(&n) || !value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                    return Err(l("ui.152a934b6e09"));
                }
                if !secure::available() {
                    return Err(l("ui.b61477e3a508"));
                }
                next.insert("apiKeyEncrypted".into(), Value::String(secure::encrypt(&value)?));
            }
        }
        save_map(&self.file, &next)?;
        *self.config.lock().unwrap() = next;
        self.core.reset(true);
        Ok(self.status())
    }
    pub fn remove(&self) -> Result<Value, String> {
        let mut m = Map::new();
        m.insert("enabled".into(), json!(true));
        save_map(&self.file, &m)?;
        *self.config.lock().unwrap() = m;
        self.core.reset(false);
        Ok(self.status())
    }
    pub async fn call(&self, op: &str, p: &Value) -> Result<Value, String> {
        let ctx = fmp_data::Ctx::parse(&json!({"key": self.key(), "enabled": self.enabled(), "msgs": msgs_value(&FMP_KEYS)}).to_string());
        match op {
            "get" => self.core.get(&ctx, p).await,
            "profile" => self.core.profile(&ctx, p).await,
            "sharesFloat" => self.core.shares_float(&ctx, p).await,
            _ => self.core.probe(&ctx).await,
        }
    }
    pub async fn probe(&self) -> Result<Value, String> {
        self.call("probe", &json!({})).await?;
        Ok(self.status())
    }
    pub async fn idle(&self) {
        self.core.idle().await
    }
}

// ------------------------------------------------------------------ dart-data (settings + key; data in penny_core)
pub struct Dart {
    core: dart_data::DartData,
    dir: PathBuf,
    file: PathBuf,
    config: Mutex<Map<String, Value>>,
}
fn local_year() -> i64 {
    let ms = now_ms() as i64;
    jiff::Timestamp::from_millisecond(ms).map(|t| t.to_zoned(jiff::tz::TimeZone::system()).year() as i64).unwrap_or(1970)
}
impl Dart {
    fn new(root: &std::path::Path) -> Dart {
        let dir = root.join("dart-data-v1");
        let _ = std::fs::create_dir_all(&dir);
        let file = root.join("dart-settings.json");
        let config = read_map(&file);
        Dart { core: dart_data::DartData::new(root), dir, file, config: Mutex::new(config) }
    }
    fn key(&self) -> String {
        match self.config.lock().unwrap().get("apiKeyEncrypted") {
            Some(v) if truthy(v) => secure::decrypt(&crate::jsutil::js_string(v)),
            _ => String::new(),
        }
    }
    pub fn status(&self) -> Value {
        let s = self.core.state();
        json!({"configured": !self.key().is_empty(), "lastSuccess": s["lastSuccess"], "lastError": s["lastError"],
            "folder": self.dir.to_string_lossy(), "source": "OpenDART", "base": DART_BASE})
    }
    fn save(&self, next: Map<String, Value>) -> Result<(), String> {
        save_map(&self.file, &next)?;
        *self.config.lock().unwrap() = next;
        Ok(())
    }
    pub fn configure(&self, p: &Value) -> Result<Value, String> {
        let k = p.get("apiKey").cloned().unwrap_or(Value::Null);
        let raw = if truthy(&k) { crate::jsutil::js_string(&k) } else { String::new() };
        let value = sec_data::js_trim(&raw).to_string();
        if !(20..=64).contains(&value.len()) || !value.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(t("en103.main.dart.keyFormat", &[]));
        }
        if !secure::available() {
            return Err(t("en103.main.dart.noEncrypt", &[]));
        }
        let mut next = self.config.lock().unwrap().clone();
        next.insert("apiKeyEncrypted".into(), Value::String(secure::encrypt(&value)?));
        self.save(next)?;
        self.core.reset();
        Ok(self.status())
    }
    pub fn remove(&self) -> Result<Value, String> {
        self.save(Map::new())?;
        self.core.reset();
        Ok(self.status())
    }
    pub async fn call(&self, op: &str, p: &Value) -> Result<Value, String> {
        let ctx = dart_data::Ctx::parse(&json!({"key": self.key(), "year": local_year(), "msgs": msgs_value(&DART_KEYS)}).to_string());
        match op {
            "get" => self.core.get(&ctx, p).await,
            _ => self.core.probe(&ctx).await,
        }
    }
    pub async fn probe(&self) -> Result<Value, String> {
        self.call("probe", &json!({})).await?;
        Ok(self.status())
    }
    pub async fn idle(&self) {
        self.core.idle().await
    }
}

// ------------------------------------------------------------------ financial-data
struct Fin {
    root: PathBuf,
    file: PathBuf,
    preferred: Mutex<Value>,
    fmp: Arc<Fmp>,
    dart: Arc<Dart>,
    sec: Arc<sec_data::Sec>,
}
static FIN: OnceLock<Arc<Fin>> = OnceLock::new();

/// fmp-data service of this userData (shared with later ports).
pub fn fmp(ctx: &Ctx) -> Arc<Fmp> {
    fin(ctx).fmp.clone()
}
/// dart-data service of this userData (shared with later ports).
pub fn dart(ctx: &Ctx) -> Arc<Dart> {
    fin(ctx).dart.clone()
}
fn fin(ctx: &Ctx) -> Arc<Fin> {
    FIN.get_or_init(|| {
        let root = ctx.user_data.clone();
        let file = root.join("financial-settings.json");
        let mut prefs = Map::new();
        prefs.insert("preferred".into(), json!("auto"));
        for (k, v) in read_map(&file) {
            prefs.insert(k, v);
        }
        Arc::new(Fin {
            fmp: Arc::new(Fmp::new(&root)),
            dart: Arc::new(Dart::new(&root)),
            sec: sec_data::service(ctx),
            preferred: Mutex::new(prefs.get("preferred").cloned().unwrap_or(Value::Null)),
            root,
            file,
        })
    })
    .clone()
}

fn valid_source(v: &Value) -> bool {
    matches!(v.as_str(), Some("auto" | "sec" | "fmp"))
}
fn is_kr(symbol: &str) -> bool {
    symbol.len() == 6 && symbol.bytes().all(|b| b.is_ascii_digit())
}

impl Fin {
    fn preferences(&self) -> Value {
        let contact = self.sec.status().get("contact").cloned().unwrap_or(Value::Null);
        json!({"preferred": self.preferred.lock().unwrap().clone(), "sec": {"contact": if truthy(&contact) { contact } else { json!("") }},
            "fmp": {"enabled": self.fmp.status()["enabled"]}})
    }
    fn configure(&self, p: &Value) -> Result<Value, String> {
        let pref = p.get("preferred").cloned().unwrap_or(Value::Null);
        if !valid_source(&pref) {
            return Err(t("en103.main.fin.source", &[]));
        }
        write_replace(&self.file, json!({"preferred": pref}).to_string().as_bytes())?;
        *self.preferred.lock().unwrap() = pref;
        Ok(self.preferences())
    }
    fn status(&self) -> Value {
        json!({"preferred": self.preferred.lock().unwrap().clone(), "sec": self.sec.status(), "fmp": self.fmp.status(), "dart": self.dart.status()})
    }
    async fn idle(&self) {
        self.fmp.idle().await;
        self.sec.idle().await;
        self.dart.idle().await;
    }
    fn remember(&self, dir: &std::path::Path, file: &std::path::Path, r: Value) -> Result<Value, String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let fetched = r.get("fetchedAt").filter(|v| truthy(v)).cloned().unwrap_or_else(|| json!(now_ms()));
        core::company_cache_write(file, &json!({"version": 1, "fetchedAt": fetched, "data": r})).map_err(|e| e.to_string())?;
        Ok(r)
    }
    async fn get(&self, p: &Value) -> Result<Value, String> {
        let sym = p.get("symbol").cloned().unwrap_or(Value::Null);
        let symbol = if truthy(&sym) { crate::jsutil::js_string(&sym).to_uppercase() } else { String::new() };
        let ok_sym = symbol.len() <= 20
            && symbol.chars().next().is_some_and(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && symbol.chars().skip(1).all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '.' || c == '^' || c == '-');
        if !ok_sym {
            return Err(t("en103.main.fin.ticker", &[]));
        }
        let dir = self.root.join("financial-data-v1");
        let file = dir.join(format!("{symbol}.json.gz"));
        let local = core::company_cache_read(&file);
        if let Some(lv) = &local {
            let fresh = lv.get("version").and_then(|v| v.as_f64()) == Some(1.0) && lv.get("fetchedAt").and_then(|v| v.as_f64()).is_some_and(|f| now_ms() - f < 6.0 * 3_600_000.0);
            if !truthy(p.get("force").unwrap_or(&Value::Null)) && fresh {
                return Ok(lv.get("data").cloned().unwrap_or(Value::Null));
            }
        }
        if is_kr(&symbol) && !truthy(&self.dart.status()["configured"]) {
            return Err(t("en103.main.fin.dartKey", &[]));
        }
        let candidates: Vec<&str> = if is_kr(&symbol) {
            vec!["dart"]
        } else {
            let order = if self.preferred.lock().unwrap().as_str() == Some("fmp") { ["fmp", "sec"] } else { ["sec", "fmp"] };
            order
                .into_iter()
                .filter(|s| if *s == "sec" { truthy(&self.sec.status()["configured"]) } else { let f = self.fmp.status(); truthy(&f["configured"]) && truthy(&f["enabled"]) })
                .collect()
        };
        // {...p, symbol}
        let mut q = p.as_object().cloned().unwrap_or_default();
        q.insert("symbol".into(), Value::String(symbol.clone()));
        let q = Value::Object(q);
        let mut errors: Vec<String> = Vec::new();
        let mut fallback: Option<Value> = None;
        for s in candidates {
            let r = match s {
                "dart" => self.dart.call("get", &q).await,
                "sec" => self.sec.get(&q).await,
                _ => self.fmp.call("get", &q).await,
            };
            match r {
                Ok(r) => {
                    if !truthy(r.get("stale").unwrap_or(&Value::Null)) {
                        match self.remember(&dir, &file, r) {
                            Ok(v) => return Ok(v),
                            Err(e) => {
                                errors.push(e);
                                continue;
                            }
                        }
                    }
                    let err = r.get("error").filter(|e| truthy(e)).map(crate::jsutil::js_string).unwrap_or_else(|| t("en103.main.fin.staleFail", &[("source", s.to_string())]));
                    if fallback.is_none() {
                        fallback = Some(r);
                    }
                    errors.push(err);
                }
                Err(e) => errors.push(e),
            }
        }
        if fallback.is_none() {
            if let Some(d) = local.as_ref().and_then(|l| l.get("data")).filter(|d| truthy(d)) {
                let mut m = d.as_object().cloned().unwrap_or_default();
                m.insert("stale".into(), json!(true));
                fallback = Some(Value::Object(m));
            }
        }
        if let Some(fb) = fallback {
            let mut m = fb.as_object().cloned().unwrap_or_default();
            let mut w: Vec<Value> = m.get("warnings").and_then(|w| w.as_array()).cloned().unwrap_or_default();
            w.extend(errors.into_iter().map(Value::String));
            m.insert("warnings".into(), Value::Array(w));
            return self.remember(&dir, &file, Value::Object(m));
        }
        Err(if errors.is_empty() { t("en103.main.fin.keySave", &[]) } else { errors.join(" / ") })
    }
    async fn import(&self, p: &Value) -> Result<Value, String> {
        self.idle().await;
        let data = p.get("data").cloned().unwrap_or(Value::Null);
        let x = data.get("preferences").cloned().filter(truthy);
        if let Some(x) = &x {
            if !valid_source(x.get("preferred").unwrap_or(&Value::Null)) || !x.get("sec").and_then(|s| s.get("contact")).is_some_and(|c| c.is_string()) {
                return Err(t("en103.main.fin.connFormat", &[]));
            }
        }
        let mode = match p.get("mode") {
            None => "merge".to_string(),
            Some(m) => crate::jsutil::js_string(m),
        };
        let (root, data2, mode2, msgs) = (self.root.clone(), data.clone(), mode.clone(), financial_bundle::msgs(&msgs_json(&BUNDLE_KEYS)));
        let out = tokio::task::spawn_blocking(move || financial_bundle::apply(&root, &data2, Some(&mode2), &msgs)).await.map_err(|e| e.to_string())??;
        if let Some(x) = x {
            let cur = self.preferences();
            let contact = x["sec"]["contact"].clone();
            if truthy(&contact) && (mode == "replace" || !truthy(&cur["sec"]["contact"])) {
                self.sec.configure(&json!({"contact": contact}))?;
            }
            if mode == "replace" {
                self.configure(&json!({"preferred": x["preferred"]}))?;
                let enabled = x.get("fmp").and_then(|f| f.get("enabled")) != Some(&json!(false));
                self.fmp.configure(&json!({"enabled": enabled}))?;
            }
        }
        Ok(out)
    }
    async fn export(&self) -> Result<Value, String> {
        let (root, msgs) = (self.root.clone(), financial_bundle::msgs(&msgs_json(&BUNDLE_KEYS)));
        let mut out = tokio::task::spawn_blocking(move || financial_bundle::collect(&root, &msgs)).await.map_err(|e| e.to_string())??;
        if let Some(o) = out.as_object_mut() {
            o.insert("preferences".into(), self.preferences());
        }
        Ok(out)
    }
}

// ------------------------------------------------------------------ asset:profile (Yahoo fund card / CoinGecko coin card, 6 h memory)
type Job = Arc<tokio::sync::OnceCell<Result<Value, String>>>;
fn profiles() -> &'static Mutex<HashMap<String, (f64, Job)>> {
    static P: OnceLock<Mutex<HashMap<String, (f64, Job)>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}
const PROFILE_TTL: f64 = 6.0 * 3600e3;

fn raw(v: Option<&Value>) -> Value {
    let Some(v) = v else { return Value::Null };
    if let Some(r) = v.get("raw").filter(|r| r.as_f64().is_some_and(f64::is_finite)) {
        return r.clone();
    }
    if v.as_f64().is_some_and(f64::is_finite) {
        return v.clone();
    }
    Value::Null
}
fn or_null(v: Option<&Value>) -> Value {
    v.filter(|x| truthy(x)).cloned().unwrap_or(Value::Null)
}
/// `a ?? b`
fn coalesce(a: Value, b: Value) -> Value {
    if a.is_null() {
        b
    } else {
        a
    }
}

async fn yahoo_fund(symbol: &Value) -> Result<Value, String> {
    let code = crate::jsutil::js_string(symbol).to_uppercase();
    let ok = code.len() <= 15
        && code.chars().next().is_some_and(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && code.chars().skip(1).all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '.' || c == '-');
    if !ok {
        return Err("ticker".into());
    }
    let b = code.as_bytes();
    let kr = (b.len() == 6 && b.iter().all(u8::is_ascii_digit)) || (b.len() == 6 && b[..4].iter().all(u8::is_ascii_digit) && b[4].is_ascii_uppercase() && b[5].is_ascii_digit());
    let tries: Vec<String> = if kr { vec![format!("{code}.KS"), format!("{code}.KQ")] } else { vec![code.replace('.', "-")] };
    let mut last: Option<String> = None;
    for y in tries {
        let url = format!(
            "https://query2.finance.yahoo.com/v10/finance/quoteSummary/{}?modules=quoteType,fundProfile,topHoldings,assetProfile,summaryProfile,summaryDetail,defaultKeyStatistics",
            percent_encoding::utf8_percent_encode(&y, URI_COMPONENT)
        );
        let r = match penny_core::yahoo_auth::get_json(&url).await {
            Ok(v) => v.get("quoteSummary").and_then(|q| q.get("result")).and_then(|r| r.get(0)).cloned(),
            Err(e) => {
                last = Some(e.message);
                continue;
            }
        };
        let Some(r) = r.filter(truthy) else { continue };
        let empty = json!({});
        let pick = |k: &str| r.get(k).filter(|v| truthy(v)).unwrap_or(&empty);
        let (fp, th, sd, ks) = (pick("fundProfile"), pick("topHoldings"), pick("summaryDetail"), pick("defaultKeyStatistics"));
        let ap = r.get("assetProfile").filter(|v| truthy(v)).or_else(|| r.get("summaryProfile").filter(|v| truthy(v))).unwrap_or(&empty);
        let mut sectors: Vec<(String, Value)> = Vec::new();
        for o in th.get("sectorWeightings").and_then(|s| s.as_array()).map(|a| a.as_slice()).unwrap_or(&[]) {
            if let Some(m) = o.as_object() {
                for (k, v) in m {
                    let w = raw(Some(v));
                    if w.as_f64().is_some_and(|f| f > 0.0) {
                        sectors.push((k.clone(), w));
                    }
                }
            }
        }
        sectors.sort_by(|a, b| b.1.as_f64().unwrap_or(0.0).partial_cmp(&a.1.as_f64().unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
        let sectors: Vec<Value> = sectors.into_iter().take(6).map(|(k, w)| json!({"sector": k, "weight": w})).collect();
        let holdings: Vec<Value> = th
            .get("holdings")
            .and_then(|h| h.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|h| json!({"symbol": or_null(h.get("symbol")), "name": or_null(h.get("holdingName")), "weight": raw(h.get("holdingPercent"))}))
            .filter(|h| truthy(&h["name"]) || truthy(&h["symbol"]))
            .take(10)
            .collect();
        let qt = r.get("quoteType");
        let name = qt.and_then(|q| q.get("longName")).filter(|v| truthy(v)).or_else(|| qt.and_then(|q| q.get("shortName")).filter(|v| truthy(v))).cloned().unwrap_or(Value::Null);
        return Ok(json!({"source": "Yahoo Finance", "yahooSymbol": y, "quoteType": or_null(qt.and_then(|q| q.get("quoteType"))), "name": name,
            "family": or_null(fp.get("family")), "category": or_null(fp.get("categoryName")), "legalType": or_null(fp.get("legalType")),
            "expenseRatio": coalesce(raw(fp.get("feesExpensesInvestment").and_then(|f| f.get("annualReportExpenseRatio"))), raw(ks.get("annualReportExpenseRatio"))),
            "totalAssets": coalesce(raw(sd.get("totalAssets")), raw(ks.get("totalAssets"))),
            "inceptionDate": or_null(ks.get("fundInceptionDate").and_then(|f| f.get("fmt"))), "yield": raw(sd.get("yield")),
            "summary": or_null(ap.get("longBusinessSummary")), "holdings": holdings, "sectors": sectors,
            "stockPosition": raw(th.get("stockPosition")), "bondPosition": raw(th.get("bondPosition")), "fetchedAt": now_ms()}));
    }
    match last {
        Some(e) => Err(e),
        None => Ok(Value::Null),
    }
}
/// encodeURIComponent's unreserved set
const URI_COMPONENT: &percent_encoding::AsciiSet =
    &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'!').remove(b'~').remove(b'*').remove(b'\'').remove(b'(').remove(b')');

async fn asset_profile(p: Value) -> Result<Value, String> {
    let kind = if p.get("kind").and_then(|k| k.as_str()) == Some("coin") { "coin" } else { "fund" };
    let sym = p.get("symbol").cloned().unwrap_or(Value::Null);
    let key = format!("{kind}:{}", if truthy(&sym) { crate::jsutil::js_string(&sym).to_uppercase() } else { String::new() });
    let job: Job = {
        let mut m = profiles().lock().unwrap();
        match m.get(&key) {
            Some((at, j)) if !truthy(p.get("force").unwrap_or(&Value::Null)) && now_ms() - at < PROFILE_TTL => j.clone(),
            _ => {
                let j: Job = Arc::new(tokio::sync::OnceCell::new());
                m.insert(key.clone(), (now_ms(), j.clone()));
                j
            }
        }
    };
    let r = job
        .get_or_init(|| async {
            if kind == "coin" {
                let base = crate::jsutil::js_string(if p.get("symbol").is_none() { &Value::Null } else { &sym });
                let base = if p.get("symbol").is_none() { "undefined".to_string() } else { base };
                let hint = p.get("name").filter(|v| truthy(v)).map(crate::jsutil::js_string).unwrap_or_default();
                core::gecko_coin(&base, &hint).await
            } else {
                let s = if p.get("symbol").is_none() { Value::String("undefined".into()) } else { sym.clone() };
                yahoo_fund(&s).await
            }
        })
        .await
        .clone();
    if r.is_err() {
        let mut m = profiles().lock().unwrap();
        if m.get(&key).is_some_and(|(_, j)| Arc::ptr_eq(j, &job)) {
            m.remove(&key);
        }
    }
    r
}

pub fn register(r: &mut Router, ctx: &Arc<Ctx>) {
    let api = fin(ctx);
    const NAMES: [&str; 19] = [
        "compass:metadata", "compass:logos", "symbol:logos", "financial:export", "financial:import", "financial:status", "financial:settings",
        "financial:configure", "financial:company", "fmp:status", "fmp:configure", "fmp:remove", "fmp:probe", "fmp:company", "fmp:profile",
        "fmp:shares-float", "dart:configure", "dart:remove", "dart:probe",
    ];
    for name in NAMES {
        let api = api.clone();
        r.handle(name, move |c| {
            let api = api.clone();
            async move {
                let p = or_obj(arg(&c, 0));
                let root = api.root.clone();
                let r: Result<Value, String> = match name {
                    "compass:metadata" => tokio::task::spawn_blocking(move || core::compass_metadata(&root, &p)).await.map_err(|e| e.to_string()).and_then(|x| x),
                    "compass:logos" => core::compass_logos(root, &p).await,
                    "symbol:logos" => core::symbol_logos(root, &p).await,
                    "financial:export" => api.export().await,
                    "financial:import" => api.import(&p).await,
                    "financial:status" => Ok(api.status()),
                    "financial:settings" => Ok(api.preferences()),
                    "financial:configure" => api.configure(&p),
                    "financial:company" => api.get(&p).await,
                    "fmp:status" => Ok(api.fmp.status()),
                    "fmp:configure" => api.fmp.configure(&p),
                    "fmp:remove" => api.fmp.remove(),
                    "fmp:probe" => api.fmp.probe().await,
                    "fmp:company" => api.fmp.call("get", &p).await,
                    "fmp:profile" => api.fmp.call("profile", &p).await,
                    "fmp:shares-float" => api.fmp.call("sharesFloat", &p).await,
                    "dart:configure" => api.dart.configure(&p),
                    "dart:remove" => api.dart.remove(),
                    _ => api.dart.probe().await,
                };
                Ok(envelope(r))
            }
        });
    }
    r.handle("asset:profile", |c| async move { Ok(envelope(asset_profile(or_obj(arg(&c, 0))).await)) });
}
